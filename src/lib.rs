//! deb-systemd-helper — SigmaOS-native port of the Debian maintainer-script
//! helper for systemd unit enable/disable state on non-systemd machines.
//!
//! Replicates the reference tool's observable behaviour: unit-file
//! resolution order, WantedBy/RequiredBy/Also/Alias/DefaultInstance link
//! closure (including its capture-variable quirks), state-file formats,
//! mask/unmask bookkeeping, Getopt::Long-style option parsing, and exit
//! codes. Operates under `DPKG_ROOT` like the original.

#![forbid(unsafe_code)]

use std::env;
use std::fs;
use std::io::{self, Write};
use std::path::Path;
use std::process::Command;

pub const SYSTEM_ENABLED_STATE_DIR: &str = "/var/lib/systemd/deb-systemd-helper-enabled";
pub const USER_ENABLED_STATE_DIR: &str = "/var/lib/systemd/deb-systemd-user-helper-enabled";
pub const SYSTEM_MASKED_STATE_DIR: &str = "/var/lib/systemd/deb-systemd-helper-masked";
pub const USER_MASKED_STATE_DIR: &str = "/var/lib/systemd/deb-systemd-user-helper-masked";

const NO_ARGS_MSG: &str = " is a program which should be called by dpkg maintscripts only.\n\
Please do not run it interactively, ever. Also see the manpage deb-systemd-helper(1).\n";

/// perl `!= 1` / `== 1` warning line numbers inside debug()/is_purge().
const DEBUG_WARN_LINE: u32 = 145;
const PURGE_WARN_LINE: u32 = 150;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Instance {
    System,
    User,
}

impl Instance {
    fn name(self) -> &'static str {
        match self {
            Instance::System => "system",
            Instance::User => "user",
        }
    }
}

/// A pending symlink: `src` lives under `/etc/systemd/<instance>/` and points
/// at `dest` (a rootless unit path).
#[derive(Debug)]
struct Link {
    dest: String,
    src: String,
}

/// Process-wide context mirroring the perl globals ($dpkg_root, $instance,
/// $quiet, $changed_sth, $!) plus env-derived flags.
pub struct Ctx {
    prog: String,
    root: String,
    instance: Instance,
    quiet: bool,
    purge: bool,
    changed: bool,
    has_systemctl: bool,
    /// Last failed-syscall errno, perl's `$!`.
    errno: i32,
    tmp_counter: u64,
    /// perl deduplicates identical warnings per process.
    warned: std::collections::HashSet<String>,
}

fn errno_str(errno: i32) -> String {
    if errno == 0 {
        return String::new();
    }
    let s = io::Error::from_raw_os_error(errno).to_string();
    match s.rfind(" (os error") {
        Some(i) => s[..i].to_string(),
        None => s,
    }
}

/// Perl numeric comparison semantics for `== 1` / `!= 1`: a numeric prefix
/// counts; trailing garbage warns but still numifies. Returns (value, warned).
fn perl_numify(s: &str) -> (f64, bool) {
    let t = s.trim_start_matches(|c: char| c.is_ascii_whitespace());
    let bytes = t.as_bytes();
    let mut i = 0;
    if i < bytes.len() && (bytes[i] == b'+' || bytes[i] == b'-') {
        i += 1;
    }
    let mut saw_digit = false;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
        saw_digit = true;
    }
    if i < bytes.len() && bytes[i] == b'.' {
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
            saw_digit = true;
        }
    }
    if !saw_digit {
        return (0.0, !t.is_empty());
    }
    if i < bytes.len() && (bytes[i] == b'e' || bytes[i] == b'E') {
        let mut j = i + 1;
        if j < bytes.len() && (bytes[j] == b'+' || bytes[j] == b'-') {
            j += 1;
        }
        let mut exp_digits = false;
        while j < bytes.len() && bytes[j].is_ascii_digit() {
            j += 1;
            exp_digits = true;
        }
        if exp_digits {
            i = j;
        }
    }
    let warned = i < bytes.len();
    (t[..i].parse::<f64>().unwrap_or(0.0), warned)
}

fn perl_basename(path: &str) -> &str {
    let t = path.trim_end_matches('/');
    match t.rfind('/') {
        Some(i) => &t[i + 1..],
        None => t,
    }
}

fn parent_dir(path: &str) -> String {
    match path.rfind('/') {
        Some(0) | None => "/".to_string(),
        Some(i) => path[..i].to_string(),
    }
}

fn is_perl_ws(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c)
}

/// Perl `split /\s+/, $s`: a leading whitespace run yields a leading empty
/// field; trailing empty fields are removed.
fn perl_split_ws(s: &str) -> Vec<String> {
    let bytes = s.as_bytes();
    let mut fields: Vec<String> = Vec::new();
    let mut i = 0;
    if i < bytes.len() && is_perl_ws(bytes[i]) {
        fields.push(String::new());
        while i < bytes.len() && is_perl_ws(bytes[i]) {
            i += 1;
        }
    }
    while i < bytes.len() {
        let start = i;
        while i < bytes.len() && !is_perl_ws(bytes[i]) {
            i += 1;
        }
        fields.push(String::from_utf8_lossy(&bytes[start..i]).into_owned());
        while i < bytes.len() && is_perl_ws(bytes[i]) {
            i += 1;
        }
    }
    fields
}

/// `s/^(["'])(.*)\g1$/` on a whitespace-free token → (inner, quote_char).
fn strip_quotes(v: &str) -> Option<(String, char)> {
    let b = v.as_bytes();
    if b.len() >= 2 && (b[0] == b'"' || b[0] == b'\'') && b[b.len() - 1] == b[0] {
        Some((v[1..v.len() - 1].to_string(), b[0] as char))
    } else {
        None
    }
}

/// `^\s*(WantedBy|RequiredBy)=(.+)$` / `^\s*Also=(.+)$` / `^\s*Alias=(.+)$`
/// (case-insensitive keyword, `=` immediately after, non-empty rhs).
/// Returns (keyword-as-written, rhs).
fn match_kv_ci(line: &str, names: &[&str]) -> Option<(String, String)> {
    let t = line.trim_start_matches(|c: char| c.is_ascii_whitespace());
    for name in names {
        let Some(prefix) = t.get(..name.len()) else {
            continue;
        };
        if prefix.eq_ignore_ascii_case(name) && t.as_bytes().get(name.len()) == Some(&b'=') {
            let rhs = &t[name.len() + 1..];
            if rhs.is_empty() {
                return None;
            }
            return Some((prefix.to_string(), rhs.to_string()));
        }
    }
    None
}

/// `^\s*DefaultInstance=\s*(["']?+)(.+)\g1\s*$` (case-insensitive).
/// Returns (quote-or-empty, $2 value).
fn match_default_instance(line: &str) -> Option<(String, String)> {
    let t = line.trim_start_matches(|c: char| c.is_ascii_whitespace());
    const KEY: &str = "DefaultInstance=";
    let prefix = t.get(..KEY.len())?;
    if !prefix.eq_ignore_ascii_case(KEY) {
        return None;
    }
    let rest = t[KEY.len()..].trim_start_matches(|c: char| c.is_ascii_whitespace());
    let b = rest.as_bytes();
    if b.is_empty() {
        return None;
    }
    if b[0] == b'"' || b[0] == b'\'' {
        let q = b[0] as char;
        // Possessive quote group: if the remainder (minus trailing whitespace)
        // does not end with the same quote plus at least one inner char, the
        // whole match fails — no fallback to the unquoted branch.
        let trimmed = rest.trim_end_matches(|c: char| c.is_ascii_whitespace());
        let tb = trimmed.as_bytes();
        if tb.len() >= 3 && tb[tb.len() - 1] == b[0] {
            return Some((q.to_string(), trimmed[1..trimmed.len() - 1].to_string()));
        }
        return None;
    }
    // Unquoted: `(.+)\s*$` — greedy .+ keeps trailing whitespace in $2.
    Some((String::new(), rest.to_string()))
}

/// `^(.*\@)(\.\w+)$` on a unit name → (prefix-through-last-@, suffix).
fn split_template(unit: &str) -> Option<(String, String)> {
    let at = unit.rfind('@')?;
    let suffix = &unit[at + 1..];
    let sb = suffix.as_bytes();
    if sb.len() >= 2
        && sb[0] == b'.'
        && sb[1..]
            .iter()
            .all(|c| c.is_ascii_alphanumeric() || *c == b'_')
    {
        Some((unit[..=at].to_string(), suffix.to_string()))
    } else {
        None
    }
}

/// Data::Dumper rendering of an arrayref of strings.
fn dumper_strings(items: &[String]) -> String {
    if items.is_empty() {
        return "$VAR1 = [];\n".to_string();
    }
    let mut out = String::from("$VAR1 = [\n");
    for (i, s) in items.iter().enumerate() {
        out.push_str("          '");
        for c in s.chars() {
            match c {
                '\\' => out.push_str("\\\\"),
                '\'' => out.push_str("\\'"),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                c if (c as u32) < 0x20 || c as u32 == 0x7f => {
                    out.push_str(&format!("\\x{{{:x}}}", c as u32));
                }
                c => out.push(c),
            }
        }
        out.push('\'');
        if i + 1 < items.len() {
            out.push(',');
        }
        out.push('\n');
    }
    out.push_str("        ];\n");
    out
}

/// perl `s,^PREFIX,REPL,` — anchored literal-prefix substitution.
fn sub_prefix(path: &str, from: &str, to: &str) -> String {
    if let Some(rest) = path.strip_prefix(from) {
        format!("{to}{rest}")
    } else {
        path.to_string()
    }
}

impl Ctx {
    pub fn new(prog: &str) -> Self {
        let root = env::var("DPKG_ROOT").unwrap_or_default();
        let has_systemctl = is_executable(&format!("{root}/bin/systemctl"))
            || is_executable(&format!("{root}/usr/bin/systemctl"));
        Ctx {
            prog: prog.to_string(),
            root,
            instance: Instance::System,
            quiet: false,
            purge: false,
            changed: false,
            has_systemctl,
            errno: 0,
            tmp_counter: 0,
            warned: std::collections::HashSet::new(),
        }
    }

    fn enabled_dir(&self) -> String {
        format!(
            "{}{}",
            self.root,
            match self.instance {
                Instance::System => SYSTEM_ENABLED_STATE_DIR,
                Instance::User => USER_ENABLED_STATE_DIR,
            }
        )
    }

    fn masked_dir(&self) -> String {
        format!(
            "{}{}",
            self.root,
            match self.instance {
                Instance::System => SYSTEM_MASKED_STATE_DIR,
                Instance::User => USER_MASKED_STATE_DIR,
            }
        )
    }

    /// `_DEB_SYSTEMD_HELPER_DEBUG == 1` with perl numify warnings.
    fn env_debug(&mut self) -> bool {
        match env::var("_DEB_SYSTEMD_HELPER_DEBUG") {
            Err(_) => false,
            Ok(v) => {
                let (n, warned) = perl_numify(&v);
                if warned {
                    let key = format!("d{DEBUG_WARN_LINE}{v}");
                    if self.warned.insert(key) {
                        eprintln!(
                            "Argument \"{v}\" isn't numeric in numeric ne (!=) at {} line {DEBUG_WARN_LINE}.",
                            self.prog
                        );
                    }
                }
                n == 1.0
            }
        }
    }

    /// `_DEB_SYSTEMD_HELPER_PURGE == 1` or the purge action set the flag.
    fn is_purge(&mut self) -> bool {
        if self.purge {
            return true;
        }
        match env::var("_DEB_SYSTEMD_HELPER_PURGE") {
            Err(_) => false,
            Ok(v) => {
                let (n, warned) = perl_numify(&v);
                if warned {
                    let key = format!("p{PURGE_WARN_LINE}{v}");
                    if self.warned.insert(key) {
                        eprintln!(
                            "Argument \"{v}\" isn't numeric in numeric eq (==) at {} line {PURGE_WARN_LINE}.",
                            self.prog
                        );
                    }
                }
                n == 1.0
            }
        }
    }

    fn debug(&mut self, msg: &str) {
        if self.env_debug() {
            eprintln!("(deb-systemd-helper DEBUG) {msg}");
        }
    }

    /// assertdpkgroot — only enforced when DPKG_ROOT is non-empty.
    fn assertdpkgroot(&self, path: &str, msg: &str) -> Result<(), String> {
        if self.root.is_empty() {
            return Ok(());
        }
        if !path.starts_with(&self.root) {
            return Err(format!("doesn't start with dpkg_root: {path} {msg}"));
        }
        if path.starts_with(&format!("{}{root}", self.root, root = self.root.as_str())) {
            return Err(format!("double dpkg_root: {path} {msg}"));
        }
        Ok(())
    }

    /// assertnotdpkgroot.
    fn assertnotdpkgroot(&self, path: &str, msg: &str) -> Result<(), String> {
        if self.root.is_empty() {
            return Ok(());
        }
        if path.starts_with(&self.root) {
            return Err(format!("starts with dpkg_root: {path} {msg}"));
        }
        Ok(())
    }

    // --- perl file-test predicates; each records $! on failure ---

    fn meta(&mut self, path: &str, follow: bool) -> Option<fs::Metadata> {
        let p = Path::new(path);
        let r = if follow {
            fs::metadata(p)
        } else {
            fs::symlink_metadata(p)
        };
        match r {
            Ok(m) => Some(m),
            Err(e) => {
                self.errno = e.raw_os_error().unwrap_or(0);
                None
            }
        }
    }

    fn is_file(&mut self, path: &str) -> bool {
        self.meta(path, true).is_some_and(|m| m.is_file())
    }
    fn exists(&mut self, path: &str) -> bool {
        self.meta(path, true).is_some()
    }
    fn is_dir(&mut self, path: &str) -> bool {
        self.meta(path, true).is_some_and(|m| m.is_dir())
    }
    fn is_symlink(&mut self, path: &str) -> bool {
        self.meta(path, false)
            .is_some_and(|m| m.file_type().is_symlink())
    }

    fn read_link(&mut self, path: &str) -> Option<String> {
        match fs::read_link(path) {
            Ok(p) => Some(p.to_string_lossy().into_owned()),
            Err(e) => {
                self.errno = e.raw_os_error().unwrap_or(0);
                None
            }
        }
    }

    fn find_unit(&mut self, scriptname: &str) -> String {
        for dir in [
            format!("/etc/systemd/{}/", self.instance.name()),
            format!("/lib/systemd/{}/", self.instance.name()),
            format!("/usr/lib/systemd/{}/", self.instance.name()),
        ] {
            if self.is_file(&format!("{}{dir}{scriptname}", self.root)) {
                return format!("{dir}{scriptname}");
            }
        }
        scriptname.to_string()
    }

    fn dsh_state_path(&self, scriptname: &str) -> String {
        format!(
            "{}/{}.dsh-also",
            self.enabled_dir(),
            perl_basename(scriptname)
        )
    }

    /// Lines of the .dsh-also state file with $dpkg_root prepended
    /// (perl `map { chomp; "$dpkg_root$_" }`). Missing/unreadable → empty.
    fn state_file_entries(&mut self, dsh_state: &str) -> Vec<String> {
        self.debug(&format!("Reading state file {dsh_state}"));
        let mut entries = Vec::new();
        if let Ok(content) = fs::read(dsh_state) {
            if !content.is_empty() {
                let mut parts: Vec<&[u8]> = content.split(|b| *b == b'\n').collect();
                // A trailing newline does not produce a phantom final line.
                if content.last() == Some(&b'\n') {
                    parts.pop();
                }
                for line in parts {
                    // chomp removes only \n; a trailing \r remains.
                    entries.push(format!("{}{}", self.root, String::from_utf8_lossy(line)));
                }
            }
        }
        entries
    }

    fn make_path(&mut self, dir: &str) {
        if dir.is_empty() || dir == "/" {
            return;
        }
        let _ = fs::create_dir_all(dir);
    }

    /// Stage `content` into `dir/.stateXXXXX.tmp` (mode 0644); returns tmp path.
    fn stage_tmp(&mut self, target_dir: &str, content: &[u8]) -> Result<String, String> {
        for _ in 0..1000 {
            self.tmp_counter += 1;
            let tmp = format!(
                "{}/.state{:08X}.tmp",
                target_dir,
                (std::process::id() as u64) << 16 | self.tmp_counter
            );
            match fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp)
            {
                Ok(mut f) => {
                    {
                        use std::os::unix::fs::PermissionsExt;
                        let _ = f.set_permissions(fs::Permissions::from_mode(0o644));
                    }
                    if let Err(e) = f.write_all(content) {
                        self.errno = e.raw_os_error().unwrap_or(0);
                        return Err(format!("unable to write {tmp}: {}", errno_str(self.errno)));
                    }
                    return Ok(tmp);
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => {
                    self.errno = e.raw_os_error().unwrap_or(0);
                    return Err(format!("unable to create {tmp}: {}", errno_str(self.errno)));
                }
            }
        }
        Err("unable to create temporary file".to_string())
    }

    fn commit_tmp(&mut self, tmp: &str, target: &str, dsh_state: &str) -> Result<(), String> {
        self.debug(&format!(
            "Renaming temp file {tmp} to state file {dsh_state}"
        ));
        if let Err(e) = fs::rename(tmp, target) {
            self.errno = e.raw_os_error().unwrap_or(0);
            return Err(format!("Unable to move {tmp} to {target}"));
        }
        Ok(())
    }

    fn touch(&mut self, path: &str) -> Result<(), String> {
        self.make_path(&parent_dir(path));
        match fs::OpenOptions::new().create(true).append(true).open(path) {
            Ok(_) => Ok(()),
            Err(_) => Err(format!("Failed to create/touch {path}")),
        }
    }

    /// Append `service_link` (rootless `/etc/systemd/...` path) to the
    /// .dsh-also state file unless an identical line exists.
    fn record_in_statefile(&mut self, dsh_state: &str, service_link: &str) -> Result<(), String> {
        self.assertdpkgroot(dsh_state, "record_in_statefile")?;
        self.assertnotdpkgroot(service_link, "record_in_statefile")?;
        self.make_path(&parent_dir(dsh_state));
        let needle = format!("{service_link}\n");
        let mut out: Vec<u8> = Vec::new();
        let mut line_exists = false;
        if self.exists(dsh_state) {
            match fs::read(dsh_state) {
                Ok(content) => {
                    for raw in content.split_inclusive(|b| *b == b'\n') {
                        if raw == needle.as_bytes() {
                            line_exists = true;
                        }
                        out.extend_from_slice(raw);
                    }
                }
                Err(_) => return Err(format!("unable to read from {dsh_state}")),
            }
        }
        if !line_exists {
            out.extend_from_slice(needle.as_bytes());
        }
        let tmp = self.stage_tmp(&parent_dir(dsh_state), &out)?;
        self.commit_tmp(&tmp, dsh_state, dsh_state)
    }

    /// Transitive link closure for a unit file.
    fn get_link_closure(
        &mut self,
        scriptname: &str,
        service_path: &str,
        mut visited: Vec<String>,
    ) -> Result<Vec<Link>, String> {
        self.assertnotdpkgroot(service_path, "get_link_closure")?;
        let _ = scriptname;
        let unit_name = perl_basename(service_path).to_string();
        let mut wanted_target = unit_name.clone();
        let mut links: Vec<Link> = Vec::new();
        let mut wants_dirs: Vec<String> = Vec::new();

        let full = format!("{}{service_path}", self.root);
        // perl: open '<' on a directory succeeds but reads yield nothing.
        let content = if self.is_dir(&full) {
            String::new()
        } else {
            match fs::read(&full) {
                Ok(b) => String::from_utf8_lossy(&b).into_owned(),
                Err(_) => return Err(format!("unable to read {full}")),
            }
        };

        for line in content.split('\n') {
            // chomp removes only \n; a trailing \r would remain in `line`.

            if let Some((kw, rhs)) = match_kv_ci(line, &["WantedBy", "RequiredBy"]) {
                let mut cap1 = kw; // $1 = (WantedBy|RequiredBy) as written
                for value in perl_split_ws(&rhs) {
                    let mut v = value.clone();
                    if let Some((inner, q)) = strip_quotes(&value) {
                        cap1 = q.to_string();
                        v = inner;
                    }
                    let mut dir = format!("/etc/systemd/{}/{v}", self.instance.name());
                    if cap1 == "WantedBy" {
                        dir.push_str(".wants");
                    }
                    if cap1 == "RequiredBy" {
                        dir.push_str(".requires");
                    }
                    wants_dirs.push(format!("{dir}/"));
                }
            }

            if let Some((_kw, rhs)) = match_kv_ci(line, &["Also"]) {
                for value in perl_split_ws(&rhs) {
                    let v = match strip_quotes(&value) {
                        Some((inner, _q)) => inner,
                        None => value.clone(),
                    };
                    if v != unit_name && !visited.contains(&v) {
                        visited.push(v.clone());
                        let sub_path = self.find_unit(&v);
                        let sub = self.get_link_closure(&v, &sub_path, visited.clone())?;
                        links.extend(sub);
                    }
                }
            }

            if let Some((_kw, rhs)) = match_kv_ci(line, &["Alias"]) {
                // $1 = the whole Alias= RHS; each value's quote-strip may
                // overwrite it with the quote char. src uses $1, not $value.
                let mut cap1 = rhs.clone();
                for value in perl_split_ws(&rhs) {
                    let mut v = value.clone();
                    if let Some((inner, q)) = strip_quotes(&value) {
                        cap1 = q.to_string();
                        v = inner;
                    }
                    if v != unit_name {
                        links.push(Link {
                            dest: service_path.to_string(),
                            src: format!("/etc/systemd/{}/{}", self.instance.name(), cap1),
                        });
                    }
                }
            }

            if let Some((_q, val)) = match_default_instance(line) {
                wanted_target = match split_template(&unit_name) {
                    Some((pre, suf)) => format!("{pre}{val}{suf}"),
                    None => unit_name.clone(),
                };
            }
        }

        for dir in wants_dirs {
            links.push(Link {
                dest: service_path.to_string(),
                src: format!("{dir}{wanted_target}"),
            });
        }
        Ok(links)
    }

    fn links_all_or_none(
        &mut self,
        scriptname: &str,
        service_path: &str,
        want_all: bool,
    ) -> Result<bool, String> {
        let links = self.get_link_closure(scriptname, service_path, Vec::new())?;
        for link in &links {
            self.assertnotdpkgroot(&link.src, "all_links_installed")?;
        }
        let mut result = want_all;
        for l in &links {
            let is_link = self.is_symlink(&format!("{}{src}", self.root, src = l.src.as_str()));
            result = if want_all {
                result && is_link
            } else {
                result && !is_link
            };
        }
        Ok(result)
    }

    fn debian_installed(&mut self, scriptname: &str) -> bool {
        self.is_file(&self.dsh_state_path(scriptname))
    }

    fn was_enabled(&mut self, scriptname: &str) -> Result<bool, String> {
        let dsh_state = self.dsh_state_path(scriptname);
        let entries = self.state_file_entries(&dsh_state);
        self.debug(&format!("Contents: {}", dumper_strings(&entries)));
        for link in &entries {
            self.assertdpkgroot(link, "was_enabled")?;
            if !self.is_symlink(link) {
                self.debug(&format!(
                    "Link {link} is missing, considering {scriptname} was-disabled."
                ));
                return Ok(false);
            }
        }
        self.debug(&format!(
            "All links present, considering {scriptname} was-enabled."
        ));
        Ok(true)
    }

    fn enable(&mut self, scriptname: &str, service_path: &str) -> Result<(), String> {
        if self.has_systemctl {
            let mut create_links = false;
            if self.debian_installed(scriptname) {
                create_links = !self.links_all_or_none(scriptname, service_path, false)?;
            } else {
                self.debug(&format!("Using systemctl preset to enable {scriptname}"));
                let systemd_root = if self.root.is_empty() {
                    "/".to_string()
                } else {
                    self.root.clone()
                };
                let inst_flag = if self.instance == Instance::User {
                    "--global"
                } else {
                    "--system"
                };
                let ok = match Command::new("systemctl")
                    .args([
                        format!("--root={systemd_root}"),
                        inst_flag.to_string(),
                        "--preset-mode=enable-only".to_string(),
                        "preset".to_string(),
                        scriptname.to_string(),
                    ])
                    .status()
                {
                    Ok(s) => s.success(),
                    Err(e) => {
                        self.errno = e.raw_os_error().unwrap_or(2);
                        false
                    }
                };
                if !ok {
                    return Err(format!(
                        "systemctl preset failed on {scriptname}: {}",
                        errno_str(self.errno)
                    ));
                }
            }
            self.make_systemd_links(scriptname, service_path, create_links)
        } else {
            self.make_systemd_links(scriptname, service_path, true)
        }
    }

    fn make_systemd_links(
        &mut self,
        scriptname: &str,
        service_path: &str,
        create_links: bool,
    ) -> Result<(), String> {
        let dsh_state = self.dsh_state_path(scriptname);
        let links = self.get_link_closure(scriptname, service_path, Vec::new())?;
        for link in &links {
            let dest = link.dest.clone();
            let mut service_link = link.src.clone();
            self.record_in_statefile(&dsh_state, &service_link)?;
            let from = format!("/etc/systemd/{}/", self.instance.name());
            let to = format!("{}/", self.enabled_dir());
            let statefile = sub_prefix(&service_link, &from, &to);
            service_link = format!("{}{service_link}", self.root);
            self.assertdpkgroot(&statefile, "make_systemd_links")?;
            self.assertdpkgroot(&service_link, "make_systemd_links")?;
            self.assertnotdpkgroot(&dest, "make_systemd_links")?;
            if self.exists(&statefile) {
                continue;
            }
            if create_links && !self.is_symlink(&service_link) {
                self.make_path(&parent_dir(&service_link));
                match symlink_file(&dest, &service_link) {
                    Ok(()) => self.changed = true,
                    Err(e) => {
                        self.errno = e.raw_os_error().unwrap_or(0);
                        return Err(format!(
                            "unable to link {service_link} to {dest}: {}",
                            errno_str(self.errno)
                        ));
                    }
                }
            }
            self.make_path(&parent_dir(&statefile));
            self.touch(&statefile)?;
        }
        Ok(())
    }

    fn update_state(&mut self, scriptname: &str, service_path: &str) -> Result<(), String> {
        let dsh_state = self.dsh_state_path(scriptname);
        let links = self.get_link_closure(scriptname, service_path, Vec::new())?;
        self.assertdpkgroot(&dsh_state, "update_state")?;
        let entries = self.state_file_entries(&dsh_state);
        self.debug(&format!(
            "Old state file contents: {}",
            dumper_strings(&entries)
        ));
        self.make_path(&parent_dir(&dsh_state));
        let mut out = Vec::new();
        for link in &links {
            self.assertnotdpkgroot(&link.src, "update_state")?;
            out.extend_from_slice(link.src.as_bytes());
            out.push(b'\n');
        }
        let tmp = self.stage_tmp(&parent_dir(&dsh_state), &out)?;
        self.commit_tmp(&tmp, &dsh_state, &dsh_state)?;
        let entries = self.state_file_entries(&dsh_state);
        self.debug(&format!(
            "New state file contents: {}",
            dumper_strings(&entries)
        ));
        Ok(())
    }

    fn remove_links(&mut self, service_path: &str) -> Result<(), String> {
        let dsh_state = self.dsh_state_path(service_path);
        let entries = self.state_file_entries(&dsh_state);
        self.debug(&format!("Contents: {}", dumper_strings(&entries)));
        self.assertdpkgroot(&dsh_state, "remove_links")?;
        self.assertnotdpkgroot(service_path, "remove_links")?;

        if self.is_purge() && self.exists(&dsh_state) {
            let _ = fs::remove_file(&dsh_state);
        }

        let from = format!("{}/etc/systemd/{}/", self.root, self.instance.name());
        let to = format!("{}/", self.enabled_dir());
        for link in &entries {
            self.assertdpkgroot(link, "remove_links")?;
            let link_state = sub_prefix(link, &from, &to);
            if self.is_purge() || self.is_symlink(link) {
                let _ = fs::remove_file(&link_state);
            }
            if !self.is_symlink(link) {
                continue;
            }
            match fs::remove_file(link) {
                Ok(_) => self.changed = true,
                Err(e) => {
                    self.errno = e.raw_os_error().unwrap_or(0);
                    eprintln!(
                        "{}: unable to remove '{}': {}",
                        self.prog,
                        link,
                        errno_str(self.errno)
                    );
                }
            }
        }

        let full = format!("{}{service_path}", self.root);
        let content = if self.is_dir(&full) {
            String::new()
        } else {
            match fs::read(&full) {
                Ok(b) => String::from_utf8_lossy(&b).into_owned(),
                Err(_) => return Ok(()),
            }
        };
        for line in content.split('\n') {
            if let Some((_kw, rhs)) = match_kv_ci(line, &["Also"]) {
                // perl uses $1 — the entire Also= RHS — not a single value.
                let sub = self.find_unit(&rhs);
                self.remove_links(&sub)?;
            }
        }
        Ok(())
    }

    fn rmdir_if_empty(&mut self, dir: &str) {
        self.debug(&format!("rmdir_if_empty {dir}"));
        // perl glob <$dir/*> sorts entries and skips dotfiles; -d follows
        // symlinks.
        if let Ok(rd) = fs::read_dir(dir) {
            let mut entries: Vec<_> = rd.flatten().collect();
            entries.sort_by_key(|e| e.file_name());
            for ent in entries {
                let name = ent.file_name();
                let name = name.to_string_lossy();
                if name.starts_with('.') {
                    continue;
                }
                let p = ent.path();
                let ps = p.to_string_lossy().into_owned();
                if self.is_dir(&ps) {
                    self.rmdir_if_empty(&ps);
                }
            }
        }
        if let Err(e) = fs::remove_dir(dir) {
            self.errno = e.raw_os_error().unwrap_or(0);
            self.debug(&format!("rmdir({dir}) failed ({})", errno_str(self.errno)));
        }
    }

    fn mask_service(&mut self, service_path: &str) -> Result<(), String> {
        let mask_link = format!(
            "{}/etc/systemd/{}/{}",
            self.root,
            self.instance.name(),
            perl_basename(service_path)
        );
        if self.exists(&mask_link) {
            if self.is_symlink(&mask_link)
                && self.read_link(&mask_link).as_deref() == Some("/dev/null")
            {
                return Ok(());
            }
            self.debug(&format!("{mask_link} already exists, not masking."));
            return Ok(());
        }
        self.make_path(&parent_dir(&mask_link));
        let _ = fs::remove_file(&mask_link);
        match symlink_file("/dev/null", &mask_link) {
            Ok(()) => self.changed = true,
            Err(e) => {
                self.errno = e.raw_os_error().unwrap_or(0);
                return Err(format!(
                    "unable to link {mask_link} to /dev/null: {}",
                    errno_str(self.errno)
                ));
            }
        }
        let from = format!("{}/etc/systemd/{}/", self.root, self.instance.name());
        let to = format!("{}/", self.masked_dir());
        let statefile = sub_prefix(&mask_link, &from, &to);
        self.make_path(&parent_dir(&statefile));
        self.touch(&statefile)
    }

    fn unmask_service(&mut self, service_path: &str) -> Result<(), String> {
        let mask_link = format!(
            "{}/etc/systemd/{}/{}",
            self.root,
            self.instance.name(),
            perl_basename(service_path)
        );
        if !self.exists(&mask_link) {
            return Ok(());
        }
        if !self.is_symlink(&mask_link)
            || self.read_link(&mask_link).as_deref() != Some("/dev/null")
        {
            self.debug(&format!(
                "Not unmasking {mask_link} because it is not a link to /dev/null"
            ));
            return Ok(());
        }
        let from = format!("{}/etc/systemd/{}/", self.root, self.instance.name());
        let to = format!("{}/", self.masked_dir());
        let statefile = sub_prefix(&mask_link, &from, &to);
        if !self.exists(&statefile) {
            self.debug(&format!(
                "Not unmasking {mask_link} because the state file {statefile} does not exist"
            ));
            return Ok(());
        }
        match fs::remove_file(&mask_link) {
            Ok(_) => self.changed = true,
            Err(e) => {
                self.errno = e.raw_os_error().unwrap_or(0);
                return Err(format!(
                    "unable to remove {mask_link}: {}",
                    errno_str(self.errno)
                ));
            }
        }
        let _ = fs::remove_file(&statefile);
        Ok(())
    }

    fn dispatch(
        &mut self,
        action: &str,
        scriptname: &str,
        service_path: &str,
        rc: &mut i32,
    ) -> Result<(), String> {
        match action {
            "is-enabled" => {
                let enabled = self.links_all_or_none(scriptname, service_path, true)?;
                if !self.quiet {
                    eprintln!("{}", if enabled { "enabled" } else { "disabled" });
                }
                if enabled {
                    *rc = 0;
                }
            }
            "was-enabled" => {
                let enabled = self.was_enabled(scriptname)?;
                if !self.quiet {
                    eprintln!("{}", if enabled { "enabled" } else { "disabled" });
                }
                if enabled {
                    *rc = 0;
                }
            }
            "update-state" => self.update_state(scriptname, service_path)?,
            "debian-installed" => {
                if self.debian_installed(scriptname) {
                    *rc = 0;
                }
            }
            "reenable" => {
                self.remove_links(service_path)?;
                self.make_systemd_links(scriptname, service_path, true)?;
            }
            "disable" => {
                self.remove_links(service_path)?;
                self.rmdir_if_empty(&format!("{}{}", self.root, SYSTEM_ENABLED_STATE_DIR));
                self.rmdir_if_empty(&format!("{}{}", self.root, USER_ENABLED_STATE_DIR));
                for sub in ["system", "user"] {
                    let base = format!("{}/etc/systemd/{sub}", self.root);
                    if let Ok(rd) = fs::read_dir(&base) {
                        let mut entries: Vec<_> = rd.flatten().collect();
                        entries.sort_by_key(|e| e.file_name());
                        for ent in entries {
                            let name = ent.file_name();
                            if name.to_string_lossy().starts_with('.') {
                                continue;
                            }
                            let ps = ent.path().to_string_lossy().into_owned();
                            if self.is_dir(&ps) {
                                self.rmdir_if_empty(&ps);
                            }
                        }
                    }
                }
            }
            "enable" => self.enable(scriptname, service_path)?,
            "mask" => self.mask_service(service_path)?,
            "unmask" => {
                self.unmask_service(service_path)?;
                self.rmdir_if_empty(&format!("{}{}", self.root, SYSTEM_MASKED_STATE_DIR));
                self.rmdir_if_empty(&format!("{}{}", self.root, USER_MASKED_STATE_DIR));
            }
            _ => {}
        }
        Ok(())
    }

    /// Top-level entry: option parsing through daemon-reload.
    pub fn run(&mut self, args: &[String]) -> i32 {
        // --- Getopt::Long emulation (auto_abbrev, getopt_compat, permute) ---
        let mut positional: Vec<String> = Vec::new();
        let mut opts_done = false;
        for a in args {
            if !opts_done && a == "--" {
                opts_done = true;
                continue;
            }
            if !opts_done && a.len() > 1 && a.starts_with('-') {
                let body = a.strip_prefix("--").unwrap_or(&a[1..]);
                let (name, has_eq) = match body.find('=') {
                    Some(p) => (&body[..p], true),
                    None => (body, false),
                };
                let resolved = if ["quiet", "user", "system"].contains(&name) {
                    Some(name)
                } else {
                    let cands: Vec<&str> = ["quiet", "user", "system"]
                        .into_iter()
                        .filter(|o| !name.is_empty() && o.starts_with(name))
                        .collect();
                    if cands.len() == 1 {
                        Some(cands[0])
                    } else {
                        None
                    }
                };
                match resolved {
                    Some(canon) => {
                        if has_eq {
                            eprintln!("Option {canon} does not take an argument");
                        } else {
                            match canon {
                                "quiet" => self.quiet = true,
                                "user" => self.instance = Instance::User,
                                "system" => self.instance = Instance::System,
                                _ => {}
                            }
                        }
                    }
                    None => eprintln!("Unknown option: {name}"),
                }
                continue;
            }
            positional.push(a.clone());
        }

        let mut action = match positional.first() {
            None => {
                print!("{}{}", self.prog, NO_ARGS_MSG);
                return 0;
            }
            Some(a) => a.clone(),
        };

        let pkg = env::var("DPKG_MAINTSCRIPT_PACKAGE").unwrap_or_default();
        if pkg.is_empty() || pkg == "0" {
            eprintln!("{} was not called from dpkg. Exiting.", self.prog);
            return 1;
        }

        if action == "purge" {
            self.purge = true;
            action = "disable".to_string();
        }
        let purge_now = self.is_purge();
        self.debug(&format!(
            "is purge = {}",
            if purge_now { "yes" } else { "no" }
        ));

        let mut rc: i32 = if matches!(
            action.as_str(),
            "is-enabled" | "was-enabled" | "debian-installed"
        ) {
            1
        } else {
            0
        };

        for scriptname in &positional[1..] {
            let service_path = self.find_unit(scriptname);
            self.debug(&format!(
                "action = {action}, scriptname = {scriptname}, service_path = {service_path}"
            ));
            if let Err(msg) = self.dispatch(&action, scriptname, &service_path, &mut rc) {
                eprintln!("{}: error: {msg}", self.prog);
                return 1;
            }
        }

        if self.root.is_empty()
            && self.changed
            && self.instance == Instance::System
            && Path::new("/run/systemd/system").is_dir()
        {
            let _ = Command::new("systemctl").arg("daemon-reload").status();
        }
        rc
    }
}

#[cfg(unix)]
fn symlink_file(src: &str, dst: &str) -> io::Result<()> {
    std::os::unix::fs::symlink(src, dst)
}

#[cfg(unix)]
fn is_executable(path: &str) -> bool {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(path)
        .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

/// Entry point used by main.rs and tests.
pub fn run_default(args: &[String], prog: &str) -> i32 {
    Ctx::new(prog).run(args)
}
