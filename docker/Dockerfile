# Both stages pin the SAME Debian release. `rust:1.97-slim` floats to a newer base than
# `debian:bookworm-slim`, and the binary then dies at startup on a missing GLIBC_2.38.
FROM rust:1.97-slim-bookworm AS build
WORKDIR /src
RUN apt-get update && apt-get install -y --no-install-recommends pkg-config && rm -rf /var/lib/apt/lists/*
COPY . .
RUN cargo build --release -p lazyman

FROM node:22-bookworm-slim AS node

# ─────────────────────────────────────────────────────────────────────────────
# THE RUNTIME IMAGE MUST BE ABLE TO BUILD AND TEST THE TARGET REPO.
#
# `verify` runs the spec's own commands — `cargo test`, `npm test`, `pytest` — and a
# missing toolchain reads as a failing check, so no PR ever opens and every EASY issue
# quarantines after three tries. That is not a bug to fix in lazyman; it is a property
# of the deployment.
#
# This image is built for a Rust target repo (lazyman watching lazyman). Pointing the
# daemon at a Node or Python repo means rebuilding this stage with that toolchain.
# ─────────────────────────────────────────────────────────────────────────────
FROM rust:1.97-slim-bookworm

# node, for the Claude Code CLI, which ships on npm. Copied from the official image
# rather than installed from apt, which on bookworm carries a far older Node.
COPY --from=node /usr/local/bin/node /usr/local/bin/node
COPY --from=node /usr/local/lib/node_modules /usr/local/lib/node_modules
RUN ln -sf /usr/local/lib/node_modules/npm/bin/npm-cli.js /usr/local/bin/npm

# git: triage clones the target repo, solve commits and pushes it.
# ca-certificates: needed against GitHub, not against the dev Gitea.
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates git \
 && rm -rf /var/lib/apt/lists/* \
 && npm install -g @anthropic-ai/claude-code \
 && npm cache clean --force

# The base image ships the cargo-clippy binary but does not register it as a rustup
# component, so the proxy refuses it with "not installed for the toolchain" — and a spec
# whose Verify block lints then fails for a reason that has nothing to do with the change.
RUN rustup component add clippy rustfmt

COPY --from=build /src/target/release/lazyman /usr/local/bin/lazyman

# The Claude CLI refuses --dangerously-skip-permissions when running as root, so the
# daemon runs unprivileged. /data must exist and be owned by it in the image: a named
# volume inherits the ownership of the image directory it is first mounted over.
RUN useradd -u 1000 -m -s /bin/bash lazy \
 && mkdir -p /data \
 && chown -R lazy:lazy /data /usr/local/cargo
USER lazy

EXPOSE 8080
VOLUME /data
CMD ["lazyman"]
