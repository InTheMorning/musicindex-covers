FROM alpine:3.24@sha256:294b683cb724975bec92580e1e685676bd4b50bda910ddb8c51d4cabeaec77e6

# Set the owner of /state for the initial volume.
RUN apk add --no-cache ca-certificates \
    && install -d -o 10001 -g 10001 /state
COPY musicindex-covers /usr/local/bin/musicindex-covers
USER 10001:10001
ENTRYPOINT ["/usr/local/bin/musicindex-covers"]
