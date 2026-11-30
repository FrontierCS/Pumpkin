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
                /// Run ignored tests with the live Docker setup.
                optional --docker
            }
            /// Copy source excerpts into the guides.
            cmd excerpts {}
        }
        /// Rewrite the EC2 provider's certificate table from AWS.
        cmd aws-certificates {}
        /// EC2 and Modal run paid workloads on the configured controller.
        cmd live {
            /// For Modal, select the GPU model of a configured class.
            optional --gpu-model model: String
            /// Kill the controller job. Allow 95 min and up to $1 on EC2 or $4 on Modal.
            optional --lost
            /// Run the ignored tests on PUMPKIN_DOCKER_CONTEXT or the default context.
            cmd docker {}
            /// Start a local controller, run examples/smoke and check its members.
            cmd controller {}
            /// Check the deployment and run examples/smoke on EC2.
            cmd ec2 {}
            /// Check the deployment and run examples/smoke, companions and assets on Modal.
            cmd modal {}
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
        /// Run these `cargo xtask` commands, and record the commit, the run IDs and the results:
        /// 1. `live docker`, `live controller` and `live controller --lost`, needing only Docker.
        /// 2. `live ec2 --lost` and `live modal --gpu-model <model> --lost`, paid runs on the
        ///    team's configured controller, with the GPU model of one of its Modal classes. Each
        ///    kills its smoke job, waits for the sandboxes to expire, and runs `pumpkin reap`
        ///    across the controller.
        cmd release {
            /// Use any tag for a local build. Pushing a tag runs the release workflow.
            required tag: String
            /// Publish the existing assets as the latest GitHub release for this tag.
            optional --publish
            /// Build again in a fresh target directory, with settings that the build must ignore,
            /// and fail unless both archives match.
            optional --reproduce
        }
        /// Fetch pinned contributor tools for offline use.
        cmd install-tools {}
    }
}
