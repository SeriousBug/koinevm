#!/bin/bash
# A container with an `sshd` in it, for the guest's `ssh` client to log into.
#
#   tools/sshd-container.sh start   # brings one up on the host's 127.0.0.1:22022
#   tools/sshd-container.sh stop
#
# The guest's loopback is the host's, so the guest dials the published port the way it dials any
# other address. The key the client uses is `tests/guest/ssh_probe_key`, whose public half is put
# in the container's authorized list, so the login is root with no password.
set -uo pipefail
cd "$(dirname "$0")/.."

name=${KOINEVM_SSHD_NAME:-koinevm-sshd}
port=${KOINEVM_SSHD_PORT:-22022}

case ${1:-start} in
start)
    if docker ps --format '{{.Names}}' | grep -qx "$name"; then exit 0; fi
    docker rm -f "$name" > /dev/null 2>&1
    docker run -d --name "$name" -p "$port:22" \
        -v "$PWD/tests/guest/ssh_probe_key.pub:/authorized.pub:ro" debian:bookworm \
        sh -c 'apt-get update -qq > /dev/null 2>&1
               apt-get install -y -qq openssh-server > /dev/null 2>&1
               mkdir -p /root/.ssh /run/sshd
               cp /authorized.pub /root/.ssh/authorized_keys
               chmod 700 /root/.ssh
               chmod 600 /root/.ssh/authorized_keys
               sed -i "s/^#*PermitRootLogin.*/PermitRootLogin yes/" /etc/ssh/sshd_config
               exec /usr/sbin/sshd -D -e' > /dev/null || {
        echo "sshd-container: docker run failed" >&2
        exit 1
    }
    for _ in $(seq 1 180); do
        if docker exec "$name" test -f /run/sshd/ready 2> /dev/null; then exit 0; fi
        if docker logs "$name" 2>&1 | grep -q "Server listening"; then
            docker exec "$name" touch /run/sshd/ready > /dev/null 2>&1
            exit 0
        fi
        sleep 1
    done
    echo "sshd-container: no sshd after 180s" >&2
    exit 1
    ;;
stop)
    docker rm -f "$name" > /dev/null 2>&1
    ;;
*)
    echo "usage: tools/sshd-container.sh start|stop" >&2
    exit 2
    ;;
esac
