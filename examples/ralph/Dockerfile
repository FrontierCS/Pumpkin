# The Ralph loop's one image: Debian 12 with Git, jq and a C toolchain, Rustup with the toolchains
# Pumpkin pins, Claude Code, the loop's scripts and prompt, and the seed bundle the operator makes.

# Claude Code 2.1.348's official executable for Linux x86-64, unmodified, by the SHA-256 that its
# release's `manifest.json` gives.
FROM scratch AS claude-code
ADD --checksum=sha256:4b9d91c439fe61367d06c797a894a59838b82b8b381425660361cf04cfcc5257 https://storage.googleapis.com/claude-code-dist-86c565f3-f756-42ad-8dfa-d59b1c096819/claude-code-releases/2.1.348/linux-x64/claude /claude

# Rustup 1.29.0's installer, by the SHA-256 that its release publishes beside it.
FROM scratch AS rustup
ADD --chmod=0555 --checksum=sha256:4acc9acc76d5079515b46346a485974457b5a79893cfb01112423c89aeb5aa10 https://static.rust-lang.org/rustup/archive/1.29.0/x86_64-unknown-linux-gnu/rustup-init /rustup-init

# Debian 12's slim image of 2026-10-27, by the digest of its index, with the packages of Debian's
# snapshot of that day, which apt checks against Debian's keys.
FROM debian@sha256:99c0b25c46d0214d5a2091092e7908907dcaecd6a962cde0ac700acee222b6f3
RUN rm --force /etc/apt/sources.list.d/debian.sources && printf 'deb [check-valid-until=no] http://snapshot.debian.org/archive/debian/20261027T000000Z bookworm main\ndeb [check-valid-until=no] http://snapshot.debian.org/archive/debian-security/20261027T000000Z bookworm-security main\n' >/etc/apt/sources.list && apt-get update && apt-get install --yes --no-install-recommends bash ca-certificates curl gcc git jq libc6-dev make openssh-client procps ripgrep tar unzip xz-utils && rm --recursive --force /var/lib/apt/lists/*
# Rustup installs the toolchains of `rust-toolchain.toml` and `cargo xtask fmt`, checking each
# against its channel's manifest. Any user may add others, since a round may change the pins.
ENV RUSTUP_HOME=/opt/rustup CARGO_HOME=/opt/cargo PATH=/opt/cargo/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
RUN --mount=type=bind,from=rustup,target=/mnt/rustup /mnt/rustup/rustup-init -y --no-modify-path --profile minimal --default-toolchain 1.99.1 --component clippy,rustfmt --target wasm32-unknown-unknown,x86_64-unknown-linux-musl && rustup toolchain install nightly-2026-11-07 --profile minimal --component rustfmt && chmod --recursive a+rwX /opt/rustup /opt/cargo
ARG RALPH_UID
RUN getent passwd "$RALPH_UID" >/dev/null || useradd --uid "$RALPH_UID" --home-dir /pumpkin/home --no-create-home --shell /bin/bash ralph
COPY --from=claude-code /claude /usr/local/bin/claude
COPY round verify PROMPT.md seed.bundle /opt/ralph/
RUN chmod 0555 /usr/local/bin/claude /opt/ralph/round /opt/ralph/verify && chmod 0444 /opt/ralph/PROMPT.md /opt/ralph/seed.bundle && mkdir --mode=1777 /work
