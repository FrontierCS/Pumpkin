use super::Retired;

pub(crate) const RULES: &[Retired] = &[
    Retired {
        word: "pod",
        replacement: "sandbox",
        exceptions: &[
            "src/app/decision/src/ops.rs",
            "src/app/schema/src/ir/container.rs",
        ],
    },
    Retired {
        word: "sidecar",
        replacement: "companion",
        exceptions: &["src/providers/modal/"],
    },
];
