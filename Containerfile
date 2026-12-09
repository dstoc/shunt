FROM docker.io/library/ubuntu:24.04

# Package the same GNU/Linux binary as the release archive. Git resolves local
# repository context; runners and model harnesses do not belong in this image.
RUN apt-get update \
    && apt-get install -y --no-install-recommends git ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && install -d -o 10001 -g 10001 -m 0700 /var/lib/shunt/deployment

COPY --chmod=0755 shunt /usr/local/bin/shunt
USER 10001:10001
ENTRYPOINT ["/usr/local/bin/shunt"]
CMD ["serve", "--deployment", "/var/lib/shunt/deployment"]
