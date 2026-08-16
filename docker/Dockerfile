# Both stages pin the SAME Debian release. `rust:1.97-slim` floats to a newer base than
# `debian:bookworm-slim`, and the binary then dies at startup on a missing GLIBC_2.38.
FROM rust:1.97-slim-bookworm AS build
WORKDIR /src
RUN apt-get update && apt-get install -y --no-install-recommends pkg-config && rm -rf /var/lib/apt/lists/*
COPY . .
RUN cargo build --release -p lazyman

# node, not plain debian: triage shells out to the Claude Code CLI, which ships on npm.
# Still bookworm, so the glibc pin above still holds.
FROM node:22-bookworm-slim
# git: triage clones the target repo to read it; phase 2 also pushes.
# ca-certificates: needed against GitHub, not against the dev Gitea.
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates git \
 && rm -rf /var/lib/apt/lists/* \
 && npm install -g @anthropic-ai/claude-code \
 && npm cache clean --force
COPY --from=build /src/target/release/lazyman /usr/local/bin/lazyman

# The Claude CLI refuses --dangerously-skip-permissions when running as root, so the
# daemon runs as the unprivileged `node` user that this base image already provides.
# /data must exist and be owned by it in the image: a named volume inherits the
# ownership of the image directory it is first mounted over.
RUN mkdir -p /data && chown -R node:node /data
USER node

EXPOSE 8080
VOLUME /data
CMD ["lazyman"]
