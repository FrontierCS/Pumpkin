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
        cmd ci {
            /// Also run the slower checks that a release needs: the release embed, rustdoc, the
            /// doctests, Terraform, and the tests that fail on a loaded machine.
            optional --full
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
            /// Start a local controller, run src/tools/xtask/src/live/smoke and check its members.
            cmd controller {}
        }
        /// Build the debug executables that `pumpkin` embeds, and print the directory that its
        /// build script reads, which holds a subdirectory for each Cargo profile. `test` and `ci`
        /// build them first.
        cmd embed {
            /// Build the static musl executables that a release embeds, into the release
            /// subdirectory and the debug one. `build`, `live`, `release` and `ci --full` build
            /// them first.
            optional --release
        }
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
