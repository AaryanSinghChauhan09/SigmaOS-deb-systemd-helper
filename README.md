# SigmaOS-deb-systemd-helper

`deb-systemd-helper`-compatible maintainer-script helper for systemd unit
enable state on machines without systemd (or inside `DPKG_ROOT` chroots).
Implements `enable`, `disable`, `purge`, `reenable`, `mask`, `unmask`,
`is-enabled`, `was-enabled`, `debian-installed`, and `update-state` with the
same `.dsh-also` state files, `/etc/systemd/<instance>/*.wants|*.requires`
symlinks, masked-state bookkeeping, `Also=`/`Alias=`/`WantedBy=`/
`RequiredBy=`/`DefaultInstance=` link-closure semantics (including upstream
capture-variable quirks), `Getopt::Long`-style option parsing, and exit
codes.

## Usage

```
deb-systemd-helper [--quiet] [--user|--system] ACTION [UNIT...]
```

Environment: `DPKG_ROOT` (operate on a chroot tree),
`DPKG_MAINTSCRIPT_PACKAGE` (required — the tool refuses to run outside dpkg
maintainer scripts), `_DEB_SYSTEMD_HELPER_DEBUG=1` (debug output),
`_DEB_SYSTEMD_HELPER_PURGE=1` (purge-mode disable).

## Verification

Differential-tested byte-for-byte against the reference implementation:
84/84 scenario sequences identical (stdout, stderr, exit codes, and full
`DPKG_ROOT` filesystem state).
