//! Arguments for the contributor commands behind Cargo's xtask alias.

use std::path::PathBuf;

xflags::xflags! {
    cmd xtask {
        /// Format the checkout's Rust and Markdown files.
        cmd fmt {}
        /// Run the checks that every PR must pass. Shows what fails, and keeps all that each
        /// check printed in target/ci/.
        cmd ci {
            /// Embed the executables that a release does, and also check the Rust docs and run
            /// their examples.
            optional --full
            /// Run just the check of this name.
            optional check: String
        }
        /// Run tests with nextest, each in its own process.
        cmd test {
            /// Rewrite the snapshots, and the tables of keys in the guides, that are out of date.
            optional --update
            /// Build and run this package's tests alone, with its own dependency features.
            optional -p, --package package: String
            /// Run the tests whose names contain this.
            optional filter: String
        }
        /// Build the executables that `pumpkin` embeds, where its build script reads them.
        cmd embed {
            /// Build static ones, which run in a sandbox, for debug and release builds of `pumpkin`.
            optional --release
        }
        /// Build Pumpkin for release into this checkout's .pumpkin/bin.
        cmd build {}
        /// Run the checks that need containerd and BuildKit.
        cmd live {
            /// Run the ignored tests against PUMPKIN_CONTAINERD_SOCKET and PUMPKIN_BUILDKIT_HOST.
            cmd containerd {
                /// Rewrite their snapshots that are out of date.
                optional --update
                /// Build and run this package's tests alone.
                optional -p, --package package: String
                /// Run the tests whose names contain this.
                optional filter: String
            }
            /// Try what a provider's program has to do on the providers of a configuration.
            cmd provider {
                required config: PathBuf
            }
            /// Run docs/examples/probe on a controller that deploy/containerd makes.
            cmd controller {}
        }
        /// Make the archive, launcher and pin of a release from HEAD, in
        /// target/release-assets/<tag>/. Pushing a tag does so on GitHub and publishes them.
        cmd release {
            required tag: String
        }
    }
}
