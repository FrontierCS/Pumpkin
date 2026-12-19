#![no_std]

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum File {
    Pumpkin,
    PumpkinAdmin,
}

impl File {
    pub const ALL: [Self; 2] = [Self::Pumpkin, Self::PumpkinAdmin];

    pub const fn name(self) -> &'static str {
        match self {
            Self::Pumpkin => "pumpkin",
            Self::PumpkinAdmin => "pumpkin-admin",
        }
    }
}

pub const REPOSITORY_URL: &str = "https://github.com/FrontierCS/Pumpkin";

pub const RELEASES_BASE_URL: &str = "https://github.com/FrontierCS/Pumpkin/releases/download";

pub const TARGET_TRIPLE: &str = "x86_64-unknown-linux-musl";
