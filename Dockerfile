# Standalone lightweight MCP stdio server for `filegram-cli --mcp`.
# Uses the prebuilt Linux binary from the matching GitHub Release.
ARG FILEGRAM_VERSION=0.2.14

FROM debian:bookworm-slim
ARG FILEGRAM_VERSION

LABEL org.opencontainers.image.source="https://github.com/filegram/filegram-cli" \
      org.opencontainers.image.description="Filegram CLI MCP server: lightweight disk space analyzer for terminals" \
      io.modelcontextprotocol.server.name="io.github.filegram/filegram-cli"

RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl xdg-utils \
    && rm -rf /var/lib/apt/lists/* \
    && curl -fsSL "https://github.com/filegram/filegram-cli/releases/download/v${FILEGRAM_VERSION}/filegram-cli-linux-x86_64" \
        -o /usr/local/bin/filegram-cli \
    && chmod 755 /usr/local/bin/filegram-cli \
    && apt-get purge -y --auto-remove curl \
    && rm -rf /var/lib/apt/lists/*

ENTRYPOINT ["/usr/local/bin/filegram-cli", "--mcp"]
