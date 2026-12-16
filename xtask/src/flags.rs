//! Arguments for the contributor commands behind Cargo's xtask alias.

use std::path::PathBuf;

xflags::xflags! {
    cmd xtask {
        /// Format the tracked Rust and Markdown files in place.
        cmd fmt {
            /// Report the files that need formatting, and change none.
            optional --check
        }
        /// Run the checks every PR must pass.
        cmd ci {}
        /// Cross-check the portable libraries and the driver simulator.
        cmd portability {
            /// Check only the libraries, excluding the simulator.
            optional --core
            /// Run seed 343 in debug on i686 Linux and compare release output for seeds 0 through
            /// 1023 on x86_64 and i686 Linux.
            optional --replay
            /// Override the Windows (x86_64, i686) and macOS (aarch64) targets. Repeat as needed.
            repeated --target triple: String
        }
        /// Check a Markdown draft for links to code at a revision that moves, and retired words.
        cmd prose {
            required file: PathBuf
            repeated more_files: PathBuf
        }
        /// Run tests with CI's test runner, each in its own process.
        cmd test {
            /// Build and run this package's tests alone, with its own dependency features.
            optional -p, --package package: String
            /// Run the tests whose names contain this.
            optional filter: String
        }
        /// Rewrite expected test output or the excerpts in the guides.
        cmd update {
            /// Run a package's tests and rewrite each expected output that differs.
            cmd snapshots {
                /// Run this package's tests, after building the workspace as CI does.
                required -p, --package package: String
                /// Run the tests whose names contain this.
                optional filter: String
                /// Run ignored tests with the live containerd and BuildKit setup.
                optional --containerd
            }
            /// Copy source excerpts into the guides.
            cmd excerpts {}
        }
        /// Rewrite the EC2 provider's certificate table from AWS.
        cmd aws-certificates {}
        /// Run checks that need containerd and BuildKit.
        cmd live {
            /// For `controller`, kill the smoke job and check `pumpkin reap` after restart.
            optional --lost
            /// Run the ignored tests against PUMPKIN_CONTAINERD_SOCKET and PUMPKIN_BUILDKIT_HOST.
            cmd containerd {}
            /// Start a local controller, run examples/smoke and check its members.
            cmd controller {}
        }
        /// Build static sandboxd and ec2-boot binaries and print the path of sandboxd.
        cmd sandboxd {}
        /// Build and install Pumpkin under <root>/bin on Linux x86-64.
        cmd build {
            /// Defaults to this checkout's .pumpkin directory.
            optional --root dir: PathBuf
            /// Defaults to x86_64-unknown-linux-musl.
            optional --target triple: String
        }
        /// Build the archive, launcher and pin from HEAD in target/release-assets/<tag>/.
        ///
        /// Check a release candidate from a clean checkout of its commit, before teams upgrade.
        /// Run `live containerd`, `live controller` and `live controller --lost`, which need only
        /// local containerd and BuildKit, and record the commit, the run IDs and the results.
        cmd release {
            /// Use any tag for a local build. Pushing a tag runs the release workflow.
            required tag: String
            /// Publish the existing assets as the latest GitHub release for this tag.
            optional --publish
            /// Rebuild from this checkout and compare the pin and archive with the published tag.
            optional --reproduce
        }
        /// Fetch pinned contributor tools for offline use.
        cmd install-tools {}
    }
}
