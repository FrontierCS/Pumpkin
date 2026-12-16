use std::collections::BTreeMap;

use schema::ir::Name;
use serde_json::json;

use crate::task::Offer;

pub(super) const EPYC: &str = "AMD EPYC 7R13 Processor";
pub(super) const H100: &str = "NVIDIA H100 80GB HBM3";
pub(super) const A100: &str = "NVIDIA A100-SXM4-80GB";

#[derive(Clone, Copy)]
pub(super) enum Catalog {
    Local,
    Compute,
    Ec2,
    Modal,
    Mixed,
}

impl Catalog {
    pub(super) fn standard(self) -> &'static str {
        match self {
            Self::Local => "sim/container",
            Self::Compute => "sim/compute",
            Self::Ec2 | Self::Mixed => "ec2/cpu",
            Self::Modal => "modal/cpu",
        }
    }

    pub(super) fn offers(self) -> BTreeMap<Name, Offer> {
        let ec2 = Name::from_static("ec2");
        let modal = Name::from_static("modal");
        match self {
            Self::Local => Offer::local(),
            Self::Compute => {
                // EC2, Modal and containerd all support assets. A declared class can omit them.
                let mut class = containerd_provider::Simulated::class();
                class.offers.assets = false;
                let classes = BTreeMap::from([(Name::from_static("compute"), class)]);
                Offer {
                    policy: placement::Offer::declared(&classes).policy,
                    classes,
                    capacity: None,
                }
                .alone()
            }
            Self::Ec2 => BTreeMap::from([(ec2, instances())]),
            Self::Modal => BTreeMap::from([(modal, sandboxes())]),
            Self::Mixed => BTreeMap::from([(ec2, instances()), (modal, sandboxes())]),
        }
    }
}

fn instances() -> Offer {
    let class = |vcpus, memory_mib, startup, flags: &[&str], model: Option<&str>| {
        json!({
            "template": "lt-0123456789abcdef0", "version": 1, "startup_seconds": startup,
            "vcpus": vcpus, "memory_mib": memory_mib, "cpu_features": flags, "cpu_model": model,
        })
    };
    // After the OS reservation, cpu ties Modal's cpu class at 3 GiB and 4 CPUs.
    let settings: ec2::Settings = serde_json::from_value(json!({
        "region": "us-west-1",
        "images": {"registry": "aws", "roles": "pumpkin/roles", "sandboxd": "pumpkin/sandboxd"},
        "timer": {"group": "pumpkin", "role_arn": "arn:aws:iam::123456789012:role/timer"},
        "classes": {
            "cpu": class(4, 4096, 60, &[], None),
            "vector": class(4, 4096, 90, &["avx2", "sse4_2"], None),
            "wide": class(2, 8192, 95, &["avx2"], None),
            "zen": class(4, 4096, 120, &["avx2", "sse4_2"], Some(EPYC)),
        }
    }))
    .unwrap();
    Offer {
        classes: settings.classes(),
        policy: ec2::POLICY,
        capacity: None,
    }
}

fn sandboxes() -> Offer {
    let settings: modal::Settings = serde_json::from_value(json!({
        "profile": "sim", "dials_from": "192.0.2.8",
        "images": {"registry": "sim", "repository": "pumpkin/roles"},
        "classes": {
            "cpu": {"cpu_millis": 4000, "memory_bytes": 3_u64 << 30, "startup_seconds": 30},
            "large": {"cpu_millis": 65000, "memory_bytes": 337_u64 << 30, "startup_seconds": 60},
            "a100": {"gpu": "A100-80GB", "gpu_model": A100, "cpu_millis": 8000,
                     "memory_bytes": 32_u64 << 30, "startup_seconds": 180},
            "h100": {"gpu": "H100!:2", "gpu_model": H100, "cpu_millis": 8000,
                     "memory_bytes": 64_u64 << 30, "startup_seconds": 240}
        }
    }))
    .unwrap();
    Offer {
        classes: settings.classes(),
        policy: modal::POLICY,
        capacity: None,
    }
}
