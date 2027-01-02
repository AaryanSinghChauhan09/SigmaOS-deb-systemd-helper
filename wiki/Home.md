# SigmaOS-deb-systemd-helper

deb-systemd-helper-compatible systemd unit enable-state manager for maintainer scripts

**Status:** Implemented · stability `beta` · rust · GPL-3.0-or-later

## Component Contract

- **Provides:** `deb-systemd-helper`, `sigmaos-deb-systemd-helper`
- **Depends on:** none declared
- **Test evidence:** `cargo test; 84/84 differential scenarios vs real deb-systemd-helper; tests/build-deb.sh PASS`
- **Next milestone:** deb-systemd-invoke companion

## Overview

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

## Packaging

`scripts/build-deb.sh` builds the binary with cargo and packs it as
`sigmaos-deb-systemd-helper_<ver>_<arch>.deb` via `dpkg-deb` for the SigmaOS Debian overlay
(`SigmaOS-pkgs-deb`, suite `trixie-sigmaos`). The binary
installs as `/usr/bin/sigmaos-deb-systemd-helper` — never the upstream archive name — so
it cannot collide with the corresponding Debian package.
`tests/build-deb.sh` verifies the package. Flags: `--debug`,
`--output=DIR`, `--version=VER` (default `0.1.0-1` from `Cargo.toml`).

## What's next

- Declared next milestone: deb-systemd-invoke companion
- Harden edge cases, extend differential tests against the reference behavior, and wire the component into the ISO image / dependent suites.
- Agent entry points: `AGENTS.md` (rules), `STATUS.md` (current state + fleet connections), `COMPONENT.toml` (contract), `wiki/` (full docs).

## See Also

## Links

- [Repository](https://github.com/AaryanSinghChauhan09/SigmaOS-deb-systemd-helper)
- [README](../README.md) · [AGENTS](../AGENTS.md) · [COMPONENT.toml](../COMPONENT.toml)
- [SigmaOS Fleet Registry](https://github.com/AaryanSinghChauhan09/SigmaOS)
- [SigmaOS Documentation](https://github.com/AaryanSinghChauhan09/SigmaOS/wiki)
