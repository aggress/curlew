# host: "reboot required" textfile collector

Curlew's host change check watches `node_reboot_required` on every host
(1 = an installed update needs a reboot, plus `node_reboot_required_packages`
with the count). Nothing ships that metric, so this directory installs a tiny
oneshot service + timer that reads the Debian/Ubuntu signals and writes them
into node_exporter's textfile directory:

- `node_reboot_required 1` when `/var/run/reboot-required` exists, the running
  kernel isn't the newest in `/lib/modules`, or libc6, dbus, a linux-image,
  linux-firmware or microcode package changed since boot (its dpkg `.list` is
  newer than the boot time); else `0`. An unreadable dpkg folder removes the
  file and fails, so the series goes missing rather than reading 0.
- `node_reboot_required_packages`: the `.pkgs` list plus those changed packages

The script (`reboot-required.sh`, POSIX sh) is passed the textfile directory
as its argument, writes `curlew_reboot_required.prom` there **atomically**
(temp file in the same directory, then `mv`), so node_exporter never reads a
half file. It exits non-zero with a clear message if the directory does not
exist.

## Find the host's textfile directory

node_exporter's textfile collector directory is a per-host setting; do not
guess it:

```sh
systemctl cat node_exporter | grep -i 'textfile'
# typically --collector.textfile.directory=/var/lib/node_exporter/textfile
# or /var/lib/prometheus/node-exporter (the Debian package default)
```

## Install

As root on each host:

```sh
install -m 0755 deploy/host/reboot-required.sh /usr/local/bin/reboot-required.sh
install -m 0644 deploy/host/curlew-reboot-required.service /etc/systemd/system/
install -m 0644 deploy/host/curlew-reboot-required.timer /etc/systemd/system/
# If node_exporter reads a root-only textfile folder before a shared one, point TEXTFILE_DIR= there
# (a group-writable shared folder could hide the series or redirect root's write):
sed -i 's|^Environment=TEXTFILE_DIR=.*|Environment=TEXTFILE_DIR=/var/lib/node_exporter/textfile-root|' \
    /etc/systemd/system/curlew-reboot-required.service
systemctl daemon-reload
systemctl enable --now curlew-reboot-required.timer
```

The timer runs the oneshot once a minute after boot, then every 10 minutes.

## Check

```sh
curl -s localhost:9100/metrics | grep node_reboot_required
# node_reboot_required 0
# node_reboot_required_packages 0
```

`node_reboot_required 1` (with a package count > 0) means the host needs a
reboot; Curlew will surface it as a "host needs a reboot" event and feed line.

## Undo

```sh
systemctl disable --now curlew-reboot-required.timer
rm /etc/systemd/system/curlew-reboot-required.service \
   /etc/systemd/system/curlew-reboot-required.timer \
   /usr/local/bin/reboot-required.sh
rm -f /var/lib/node_exporter/textfile-root/curlew_reboot_required.prom
systemctl daemon-reload
```
