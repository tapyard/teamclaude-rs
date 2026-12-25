#!/bin/sh
# Runs as root of a fresh user/mount/network/pid namespace and turns it into the closed world the scenarios run in, then
# drops to the ordinary uid and runs the worker. Usage: ns.sh <uid> <gid> <real home> <command> [args...]
#
# Nothing here outlives the namespace: there is only a loopback interface, every address on the internet routes to it, names
# are answered by the DNS server of provider.mjs, and the real home's credentials and the user's sockets are covered.
set -e
uid=$1; gid=$2; home=$3; shift 3

mount -t proc proc /proc
ip link set lo up
ip route add local 0.0.0.0/0 dev lo
ip -6 route add local ::/0 dev lo 2>/dev/null || true
echo 0 > /proc/sys/net/ipv4/ip_unprivileged_port_start

mount -t tmpfs -o mode=755 tmpfs /mnt
mkdir -p /mnt/etc
printf '127.0.0.1 localhost\n::1 localhost\n' > /mnt/etc/hosts
printf 'nameserver 127.0.0.1\noptions timeout:2 attempts:2\n' > /mnt/etc/resolv.conf
printf 'passwd: files\ngroup: files\nhosts: files dns\n' > /mnt/etc/nsswitch.conf
for f in hosts resolv.conf nsswitch.conf; do
  if [ -e "/etc/$f" ]; then mount --bind "/mnt/etc/$f" "/etc/$f"; fi
done
# systemd-resolved, D-Bus, the user's agents: sockets which ignore the network namespace.
mount -t tmpfs tmpfs /run
for d in .claude .codex .config .aws .ssh; do
  if [ -d "$home/$d" ]; then mount -t tmpfs tmpfs "$home/$d"; fi
done

chmod 777 /mnt
cd /mnt
exec unshare -U --map-user="$uid" --map-group="$gid" "$@"
