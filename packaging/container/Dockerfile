FROM ubuntu:24.04@sha256:9a04f13b3f80ef056361e30868593b1cfd2279fe19e4081cb93a90bf56819d6a

ARG DEVATLAS_VERSION
LABEL org.opencontainers.image.source="https://github.com/Akgithub2028/DevAtlas" \
      org.opencontainers.image.title="DevAtlas Community" \
      org.opencontainers.image.description="Headless Linux workspace search with the DevAtlas Community CLI and daemon" \
      org.opencontainers.image.version="$DEVATLAS_VERSION"

COPY --chmod=644 devatlas.deb /tmp/devatlas.deb
RUN apt-get update \
    && apt-get install -y --no-install-recommends /tmp/devatlas.deb git \
    && rm -rf /var/lib/apt/lists/* /tmp/devatlas.deb \
    && groupadd --gid 10001 devatlas \
    && useradd --uid 10001 --gid devatlas --home-dir /data --no-create-home --shell /usr/sbin/nologin devatlas \
    && install -d -m 0700 -o devatlas -g devatlas /data /run/devatlas \
    && install -d -m 0755 /workspace

ENV XDG_RUNTIME_DIR=/run/devatlas \
    XDG_DATA_HOME=/data/share \
    XDG_CACHE_HOME=/data/cache \
    XDG_CONFIG_HOME=/data/config \
    XDG_STATE_HOME=/data/state
USER 10001:10001
WORKDIR /workspace
CMD ["/usr/bin/devatlasd", "--foreground"]
