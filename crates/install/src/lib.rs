#![no_std]

macro_rules! files {
    (@is_executable executable) => {
        true
    };
    (@is_executable link) => {
        true
    };
    (@is_executable data) => {
        false
    };
    (@is_link link) => {
        true
    };
    (@is_link $kind:ident) => {
        false
    };
    ($($(#[$doc:meta])* $file:ident = $name:literal, $kind:ident;)*) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub enum File {
            $($(#[$doc])* $file,)*
        }

        impl File {
            pub const ALL: [Self; [$(Self::$file),*].len()] = [$(Self::$file),*];

            pub const fn name(self) -> &'static str {
                match self {
                    $(Self::$file => $name,)*
                }
            }

            pub const fn is_executable(self) -> bool {
                match self {
                    $(Self::$file => files!(@is_executable $kind),)*
                }
            }

            pub const fn is_link(self) -> bool {
                match self {
                    $(Self::$file => files!(@is_link $kind),)*
                }
            }
        }
    };
}

files! {
    Pumpkin = "pumpkin", executable;
    PumpkinAdmin = "pumpkin-admin", link;
    Buildifier = "buildifier", executable;
    Ec2Boot = "ec2-boot", executable;
    Sandboxd = "sandboxd", executable;
    ModalHelper = "pumpkin-modal.py", data;
    ModalLock = "pumpkin-modal.py.lock", data;
}

const _: () = assert!(matches!(File::ALL[0], File::Pumpkin));

pub const RELEASES_BASE_URL: &str = "https://github.com/FrontierCS/Pumpkin/releases/download";

pub const TARGET_TRIPLE: &str = "x86_64-unknown-linux-musl";
