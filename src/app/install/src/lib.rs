#![no_std]

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum File {
    Pumpkin,
    PumpkinAdmin,
}

impl File {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Pumpkin => "pumpkin",
            Self::PumpkinAdmin => "pumpkin-admin",
        }
    }
}
