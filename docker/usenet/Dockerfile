# syntax=docker/dockerfile:1
FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends python3 libarchive-tools par2 \
    && rm -rf /var/lib/apt/lists/*
# install creates a fresh inode without inherited host NAS access lists.
COPY worker.py /tmp/worker.py
RUN install -m 0444 /tmp/worker.py /usr/local/bin/worker.py && rm /tmp/worker.py
USER 1000:1000
WORKDIR /jobs
ENTRYPOINT ["/usr/bin/python3", "-IB", "/usr/local/bin/worker.py"]
