# SPDX-FileCopyrightText: 2026 TorrPlay
#
# SPDX-License-Identifier: MIT

# Ubuntu 24.04. Use a digest-only reference so Skopeo can inspect this index.
FROM ubuntu@sha256:168a88cc61bdd95c8f871e3903d4e0a525e340c2b28a70dadd6d1503ecc7c391

ARG SOURCE_URL=https://github.com/skunkie/torrplay-rs
ARG REVISION
ARG VERSION
LABEL org.opencontainers.image.source=$SOURCE_URL \
      org.opencontainers.image.revision=$REVISION \
      org.opencontainers.image.version=$VERSION \
      org.opencontainers.image.licenses=MIT

RUN apt-get update \
    && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
        ca-certificates curl libgcc-s1 \
    && install -d /usr/share/doc/torrplay \
    && dpkg-query -W -f='${db:Status-Status}\t${Package}\t${Architecture}\t${Version}\t${source:Package}\t${source:Version}\n' > /tmp/ubuntu-packages \
    && printf 'package\tarchitecture\tversion\tsource_package\tsource_version\n' > /usr/share/doc/torrplay/ubuntu-sources.tsv \
    && awk -F '\t' '$1 == "installed" { sub(/^[^\t]*\t/, ""); print }' /tmp/ubuntu-packages \
        >> /usr/share/doc/torrplay/ubuntu-sources.tsv \
    && rm -rf /var/lib/apt/lists/* /tmp/ubuntu-packages \
    && install -d -m 0750 -o 10001 -g 10001 /data /data/downloads

COPY --chmod=0755 torrplay torrplay-ready /usr/local/bin/
COPY --chmod=0644 MIT.txt THIRD-PARTY-NOTICES.txt /usr/share/doc/torrplay/

USER 10001:10001
EXPOSE 8642/tcp 4240/tcp
HEALTHCHECK --interval=10s --timeout=3s --start-period=30s CMD ["/usr/local/bin/torrplay-ready"]
ENTRYPOINT ["/usr/local/bin/torrplay"]
CMD ["--data-dir", "/data"]
