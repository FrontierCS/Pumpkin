use super::Retired;

pub(crate) const RULES: &[Retired] = &[
    Retired {
        word: "pod",
        replacement: "sandbox",
        exceptions: &[
            "crates/decision/src/ops.rs",
            "crates/engine/src/prune.rs",
            "crates/schema/src/ir/container.rs",
        ],
    },
    Retired {
        word: "sidecar",
        replacement: "companion",
        exceptions: &["providers/modal/"],
    },
];
