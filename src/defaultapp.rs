//! Built-in "set default app" support.
//!
//! The action lists the openers already configured for a file's MIME type,
//! writes a first-match override into both nnnyaz and Yazi config files, and
//! updates the XDG default association when the opener maps to a `.desktop`
//! entry. Everything is derived from the user's installed desktop entries and
//! open-with rules; no application names are hardcoded here.

use std::{
    collections::BTreeMap,
    env, fs,
    path::{Path, PathBuf},
    process::Command,
};

use crate::{config, openwith};

// These markers are shared with Yazi's config so both file managers can keep
// the same hand-written override block in sync.
const OVERRIDE_START: &str = "# >>> default app overrides >>>";
const OVERRIDE_END: &str = "# <<< default app overrides <<<";

const INTERNAL: &[&str] = &[
    "open",
    "play",
    "edit",
    "reveal",
    "extract",
    "download",
    "set-wallpaper",
    "set-default-app",
    "set-default-opener",
    "trash-restore",
    "trash-empty",
];

const GENERIC_LAUNCHERS: &[&str] = &[
    "env",
    "sh",
    "bash",
    "zsh",
    "fish",
    "flatpak",
    "snap",
    "xdg-open",
    "gio",
    "gtk-launch",
];

/// One selectable opener in the default-app menu.
#[derive(Clone, Debug)]
pub struct Candidate {
    /// Opener name used in the menu and as a fallback in the nnnyaz config.
    pub name: String,
    /// Human-readable label for the menu.
    pub desc: String,
    /// Desktop entry id for `xdg-mime default`, when known.
    pub desktop: Option<String>,
    /// Canonical identity: `desktop:<id>` or `custom:<opener name>`.
    key: String,
    /// Config path -> opener name in that config.
    names: BTreeMap<PathBuf, String>,
}

type OpenerMap = BTreeMap<String, (String, Option<String>)>;

/// Desktop entry id -> `Exec` line, collected from the XDG data dirs.
fn desktop_entries() -> BTreeMap<String, String> {
    let home = env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    let mut dirs: Vec<PathBuf> = Vec::new();
    let mut add = |path: PathBuf| {
        if !dirs.contains(&path) {
            dirs.push(path);
        }
    };
    if let Some(dir) = env::var_os("XDG_DATA_HOME") {
        add(PathBuf::from(dir).join("applications"));
    } else if !home.as_os_str().is_empty() {
        add(home.join(".local/share/applications"));
    }
    for base in env::var("XDG_DATA_DIRS")
        .unwrap_or_else(|_| "/usr/local/share:/usr/share".into())
        .split(':')
        .filter(|part| !part.is_empty())
    {
        add(PathBuf::from(base).join("applications"));
    }
    add(PathBuf::from("/var/lib/flatpak/exports/share/applications"));
    if !home.as_os_str().is_empty() {
        add(home.join(".local/share/flatpak/exports/share/applications"));
    }
    add(PathBuf::from("/var/lib/snapd/desktop/applications"));

    let mut out = BTreeMap::new();
    for dir in dirs {
        let Ok(rd) = fs::read_dir(dir) else {
            continue;
        };
        for entry in rd.flatten() {
            let path = entry.path();
            if path.extension().and_then(|v| v.to_str()) != Some("desktop") {
                continue;
            }
            let Some(id) = path.file_name().and_then(|v| v.to_str()) else {
                continue;
            };
            if out.contains_key(id) {
                continue;
            }
            let Ok(text) = fs::read_to_string(&path) else {
                continue;
            };
            if let Some(exec) = text
                .lines()
                .map(str::trim)
                .find_map(|line| line.strip_prefix("Exec="))
            {
                if !exec.trim().is_empty() {
                    out.insert(id.to_string(), exec.trim().to_string());
                }
            }
        }
    }
    out
}

fn words(command: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut quote = None;
    for c in command.chars() {
        if let Some(q) = quote {
            if c == q {
                quote = None;
            } else {
                current.push(c);
            }
            continue;
        }
        match c {
            '\'' | '"' => quote = Some(c),
            c if c.is_whitespace() => {
                if !current.is_empty() {
                    out.push(std::mem::take(&mut current));
                }
            }
            _ => current.push(c),
        }
    }
    if !current.is_empty() {
        out.push(current);
    }
    out
}

fn program_of(argv: &[String]) -> Option<&str> {
    argv.iter()
        .find(|word| {
            !word.is_empty()
                && !word.starts_with('-')
                && !(word.contains('=') && !word.starts_with('/'))
        })
        .map(String::as_str)
}

fn program_key(command: &str) -> Option<String> {
    let argv = words(command);
    program_of(&argv).map(binary_key)
}

fn launcher_name(word: &str) -> String {
    Path::new(word)
        .file_name()
        .and_then(|v| v.to_str())
        .unwrap_or(word)
        .to_lowercase()
}

fn version_suffix(text: &str) -> bool {
    let text = text.strip_prefix('v').unwrap_or(text);
    !text.is_empty() && text.chars().all(|c| c.is_ascii_digit() || c == '.')
}

/// Normalize an executable name for matching openers with desktop entries.
/// Version suffixes such as `viewer-3.2` are dropped, while dotted desktop ids
/// like `org.example.viewer` are kept intact.
fn binary_key(spec: &str) -> String {
    let name = launcher_name(spec);
    let cut = name.char_indices().find_map(|(i, c)| {
        if matches!(c, '-' | '_' | '.') && version_suffix(&name[i + c.len_utf8()..]) {
            Some(i)
        } else {
            None
        }
    });
    name[..cut.unwrap_or(name.len())]
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect()
}

fn desktop_key(app_id: &str) -> String {
    format!(
        "desktop_{}",
        app_id
            .trim_end_matches(".desktop")
            .to_lowercase()
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
            .collect::<String>()
    )
}

fn looks_like_desktop_id(value: &str, entries: &BTreeMap<String, String>) -> bool {
    entries.contains_key(value) || entries.contains_key(&format!("{value}.desktop"))
}

fn same_desktop_id(left: &str, right: &str) -> bool {
    left.trim_end_matches(".desktop") == right.trim_end_matches(".desktop")
}

fn desktop_id_for(name: &str, command: &str, entries: &BTreeMap<String, String>) -> Option<String> {
    if let Some(id) = name.strip_prefix("desktop_") {
        for app_id in entries.keys() {
            if desktop_key(app_id) == format!("desktop_{}", id.to_lowercase()) {
                return Some(app_id.clone());
            }
        }
    }
    let argv = words(command);
    let first = argv.first().map(String::as_str).unwrap_or_default();
    let launcher = launcher_name(first);
    if matches!(launcher.as_str(), "gtk-launch" | "gio") {
        for candidate in argv.iter().skip(2).chain(argv.iter().skip(1).take(1)) {
            if looks_like_desktop_id(candidate, entries) {
                let id = if entries.contains_key(candidate) {
                    candidate.clone()
                } else if let Some(rest) = candidate.strip_suffix(".desktop") {
                    rest.to_string()
                } else {
                    format!("{candidate}.desktop")
                };
                if entries.contains_key(&id) {
                    return Some(id);
                }
            }
        }
    }
    let prog = program_of(&argv)?;
    if GENERIC_LAUNCHERS.contains(&launcher_name(prog).as_str()) {
        return None;
    }
    let key = binary_key(prog);
    entries.iter().find_map(|(id, exec)| {
        let exec_words = words(exec);
        program_of(&exec_words)
            .filter(|candidate| binary_key(candidate) == key)
            .map(|_| id.clone())
    })
}

fn parse_toml(path: &Path) -> Option<toml::Value> {
    fs::read_to_string(path)
        .ok()
        .and_then(|text| toml::from_str(&text).ok())
}

/// Name, command, and optional description for each configured opener.
fn parse_openers(doc: Option<&toml::Value>) -> OpenerMap {
    let Some(table) = doc
        .and_then(|d| d.get("opener"))
        .and_then(toml::Value::as_table)
    else {
        return OpenerMap::new();
    };
    let mut out = OpenerMap::new();
    for (name, value) in table {
        let entry = if value.is_array() {
            value.as_array().and_then(|items| items.first())
        } else {
            Some(value)
        };
        let Some(entry) = entry.and_then(toml::Value::as_table) else {
            continue;
        };
        let Some(run) = entry.get("run").and_then(toml::Value::as_str) else {
            continue;
        };
        if run.is_empty() {
            continue;
        }
        let desc = entry
            .get("desc")
            .and_then(toml::Value::as_str)
            .filter(|d| !d.is_empty())
            .map(str::to_string);
        out.insert(name.clone(), (run.to_string(), desc));
    }
    out
}

fn expand_braces(pattern: &str) -> Vec<String> {
    let (start, end) = (pattern.find('{'), pattern.find('}'));
    let (Some(start), Some(end)) = (start, end) else {
        return vec![pattern.to_string()];
    };
    if end < start {
        return vec![pattern.to_string()];
    }
    pattern[start + 1..end]
        .split(',')
        .map(|choice| format!("{}{}{}", &pattern[..start], choice, &pattern[end + 1..]))
        .collect()
}

fn wildcard(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti, mut star, mut mark) = (0, 0, None, 0);
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            pi += 1;
            mark = ti;
        } else if let Some(s) = star {
            pi = s + 1;
            mark += 1;
            ti = mark;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

fn pattern_matches(pattern: &str, mime: &str) -> bool {
    expand_braces(pattern)
        .iter()
        .any(|expanded| wildcard(expanded, mime))
}

/// Opener names from the first `[open]` rule matching `mime`.
fn matching_uses(doc: Option<&toml::Value>, mime: &str) -> Vec<String> {
    let Some(open) = doc
        .and_then(|d| d.get("open"))
        .and_then(toml::Value::as_table)
    else {
        return Vec::new();
    };
    for key in ["prepend_rules", "rules", "append_rules"] {
        let Some(rules) = open.get(key).and_then(toml::Value::as_array) else {
            continue;
        };
        for rule in rules {
            let pattern = rule.get("mime").and_then(toml::Value::as_str).unwrap_or("");
            if !pattern_matches(pattern, mime) {
                continue;
            }
            return match rule.get("use") {
                Some(toml::Value::String(name)) => vec![name.clone()],
                Some(toml::Value::Array(names)) => names
                    .iter()
                    .filter_map(toml::Value::as_str)
                    .map(str::to_string)
                    .collect(),
                _ => Vec::new(),
            };
        }
    }
    Vec::new()
}

/// Find the opener name that represents `key` in one config. The canonical
/// desktop id keeps configs in sync even when their opener names differ.
fn opener_name_for(
    doc: Option<&toml::Value>,
    key: &str,
    entries: &BTreeMap<String, String>,
) -> Option<String> {
    let openers = parse_openers(doc);
    let (kind, value) = key.split_once(':').unwrap_or(("custom", key));
    if kind == "custom" {
        return openers.contains_key(value).then(|| value.to_string());
    }
    if kind != "desktop" {
        return None;
    }
    let wanted_key = desktop_key(value);
    if openers.contains_key(&wanted_key) {
        return Some(wanted_key);
    }
    for (name, (command, _)) in &openers {
        let argv = words(command);
        let launcher = launcher_name(argv.first().map(String::as_str).unwrap_or_default());
        if matches!(launcher.as_str(), "gtk-launch" | "gio")
            && argv
                .iter()
                .skip(1)
                .any(|word| looks_like_desktop_id(word, entries) && same_desktop_id(word, value))
        {
            return Some(name.clone());
        }
    }
    let wanted = entries.get(value).and_then(|exec| program_key(exec))?;
    openers
        .iter()
        .find_map(|(name, (command, _))| (program_key(command)? == wanted).then(|| name.clone()))
}

/// Collect candidates from every config, deduplicated by desktop entry or
/// opener name. Each candidate remembers the opener name to use per config.
fn collect_candidates(
    mime: &str,
    entries: &BTreeMap<String, String>,
    configs: &[(PathBuf, Option<toml::Value>)],
) -> Vec<Candidate> {
    let mut found: BTreeMap<String, Candidate> = BTreeMap::new();
    for (path, doc) in configs {
        let openers = parse_openers(doc.as_ref());
        for name in matching_uses(doc.as_ref(), mime) {
            if INTERNAL.contains(&name.as_str()) || name.starts_with("nnnyaz:") {
                continue;
            }
            let Some((command, opener_desc)) = openers.get(&name) else {
                continue;
            };
            let desktop = desktop_id_for(&name, command, entries);
            let key = desktop
                .as_ref()
                .map(|id| format!("desktop:{id}"))
                .unwrap_or_else(|| format!("custom:{name}"));
            let fallback_desc = desktop
                .as_ref()
                .and_then(|id| Path::new(id).file_stem())
                .and_then(|stem| stem.to_str())
                .unwrap_or(&name)
                .to_string();
            let desc = opener_desc.clone().unwrap_or(fallback_desc);
            let candidate = found.entry(key.clone()).or_insert_with(|| Candidate {
                name: name.clone(),
                desc: desc.clone(),
                desktop: desktop.clone(),
                key: key.clone(),
                names: BTreeMap::new(),
            });
            if candidate.desc == name && desc != name {
                candidate.desc = desc.clone();
            }
            candidate.names.insert(path.clone(), name.clone());
        }
    }
    let mut out: Vec<Candidate> = found.into_values().collect();
    out.sort_by_key(|a| a.desc.to_lowercase());
    out
}

/// Openers that can handle `path`, deduplicated by desktop entry or opener name.
pub fn candidates(path: &Path, doc: Option<&toml::Value>) -> Vec<Candidate> {
    let Some(mime) = openwith::file_mime(path) else {
        return Vec::new();
    };
    let entries = desktop_entries();
    let paths = config_paths();
    let configs: Vec<(PathBuf, Option<toml::Value>)> = paths
        .iter()
        .enumerate()
        .map(|(i, path)| {
            let parsed = if i == 0 && doc.is_some() {
                doc.cloned()
            } else {
                parse_toml(path)
            };
            (path.clone(), parsed)
        })
        .collect();
    collect_candidates(&mime, &entries, &configs)
}

fn prepend_rule(doc: &mut Option<toml::Value>, mime: &str, uses: &[String]) {
    if doc.is_none() {
        *doc = Some(toml::Value::Table(Default::default()));
    }
    let root = doc
        .as_mut()
        .expect("config initialized")
        .as_table_mut()
        .expect("config table");
    let open = root
        .entry("open")
        .or_insert_with(|| toml::Value::Table(Default::default()))
        .as_table_mut()
        .expect("open table");
    let rules = open
        .entry("prepend_rules")
        .or_insert_with(|| toml::Value::Array(Vec::new()))
        .as_array_mut()
        .expect("prepend_rules array");
    rules.retain(|rule| {
        rule.get("mime")
            .and_then(toml::Value::as_str)
            .is_none_or(|pattern| pattern != mime)
    });
    let mut rule = toml::value::Table::new();
    rule.insert("mime".into(), toml::Value::String(mime.to_string()));
    rule.insert(
        "use".into(),
        toml::Value::Array(
            uses.iter()
                .map(|name| toml::Value::String(name.clone()))
                .collect(),
        ),
    );
    rules.insert(0, toml::Value::Table(rule));
}

fn quote(value: &str) -> String {
    toml::Value::String(value.to_string()).to_string()
}

fn rule_line(mime: &str, uses: &[String]) -> String {
    let list = uses
        .iter()
        .map(|name| quote(name))
        .collect::<Vec<_>>()
        .join(", ");
    format!("    {{ mime = {}, use = [{list}] }},", quote(mime))
}

fn line_has_mime(line: &str, mime: &str) -> bool {
    let quoted = quote(mime);
    line.contains(&format!("mime = {quoted}")) || line.contains(&format!("mime: {quoted}"))
}

/// Insert or replace a marker-delimited override in a TOML config's text.
fn upsert_override(text: &str, mime: &str, uses: &[String]) -> String {
    let line = rule_line(mime, uses);
    let lines: Vec<&str> = text.lines().collect();
    if let Some(start) = lines.iter().position(|l| l.trim() == OVERRIDE_START) {
        let end = lines[start + 1..]
            .iter()
            .position(|l| l.trim() == OVERRIDE_END)
            .map(|offset| start + 1 + offset)
            .unwrap_or(lines.len());
        let mut kept: Vec<String> = lines[start + 1..end]
            .iter()
            .filter(|l| !line_has_mime(l, mime))
            .map(|l| l.to_string())
            .collect();
        kept.push(line);
        let mut out: Vec<String> = lines[..start].iter().map(|l| l.to_string()).collect();
        out.push(OVERRIDE_START.into());
        out.extend(kept);
        out.push(OVERRIDE_END.into());
        out.extend(lines[end..].iter().map(|l| l.to_string()));
        return format!("{}\n", out.join("\n"));
    }

    let mut out: Vec<String> = lines.iter().map(|l| l.to_string()).collect();
    // Add the marker inside an existing rules array. Putting a bare rule under
    // `[open]` would not be a valid TOML array entry.
    let insert_at = ["prepend_rules", "rules", "append_rules"]
        .iter()
        .find_map(|key| {
            out.iter().position(|line| {
                line.trim_start().starts_with(key) && line.trim_end().ends_with('[')
            })
        });
    match insert_at {
        Some(at) => {
            out.insert(at + 1, OVERRIDE_START.into());
            out.insert(at + 2, line);
            out.insert(at + 3, OVERRIDE_END.into());
        }
        None => {
            let open_table = out.iter().position(|line| line.trim() == "[open]");
            if let Some(at) = open_table {
                out.insert(at + 1, String::new());
                out.insert(at + 2, "prepend_rules = [".into());
                out.insert(at + 3, OVERRIDE_START.into());
                out.insert(at + 4, line);
                out.insert(at + 5, OVERRIDE_END.into());
                out.insert(at + 6, "]".into());
            } else {
                if !out.last().is_some_and(|l| l.is_empty()) {
                    out.push(String::new());
                }
                out.push("[open]".into());
                out.push("prepend_rules = [".into());
                out.push(OVERRIDE_START.into());
                out.push(line);
                out.push(OVERRIDE_END.into());
                out.push("]".into());
            }
        }
    }
    format!("{}\n", out.join("\n"))
}

fn atomic_write(path: &Path, text: &str) -> std::io::Result<()> {
    let mut tmp = path.as_os_str().to_os_string();
    tmp.push(".nnnyaz-default.tmp");
    let tmp = PathBuf::from(tmp);
    fs::write(&tmp, text)?;
    match fs::rename(&tmp, path) {
        Ok(()) => Ok(()),
        Err(err) => {
            let _ = fs::remove_file(&tmp);
            Err(err)
        }
    }
}

fn yazi_config_path() -> Option<PathBuf> {
    if let Some(dir) = env::var_os("YAZI_CONFIG_HOME") {
        return Some(PathBuf::from(dir).join("yazi.toml"));
    }
    if let Some(dir) = env::var_os("XDG_CONFIG_HOME") {
        return Some(PathBuf::from(dir).join("yazi/yazi.toml"));
    }
    env::var_os("HOME").map(|home| PathBuf::from(home).join(".config/yazi/yazi.toml"))
}

fn config_paths() -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Some(dir) = config::config_dir() {
        out.push(dir.join("config.toml"));
    }
    if let Some(path) = yazi_config_path() {
        if !out.contains(&path) {
            out.push(path);
        }
    }
    out
}

/// Put `name` first while keeping every opener from the rule being replaced.
///
/// Utility openers such as `open`, `reveal`, and `set-wallpaper` must survive a
/// default-app change. `INTERNAL` only filters menu candidates; it must not
/// filter the rule written back to config.
fn uses_for(mime: &str, name: &str, doc: Option<&toml::Value>) -> Vec<String> {
    let mut uses = vec![name.to_string()];
    for existing in matching_uses(doc, mime) {
        if existing != name {
            uses.push(existing);
        }
    }
    uses
}

/// Persist `candidate` as the first matching opener for `mime`.
pub fn apply(
    mime: &str,
    candidate: &Candidate,
    doc: &mut Option<toml::Value>,
) -> Result<String, String> {
    let entries = desktop_entries();
    let paths = config_paths();
    let nnnyaz_path = paths.first().cloned();
    let mut updated = 0;
    let mut errors = Vec::new();
    let mut xdg_updated = false;

    for path in &paths {
        let text = match fs::read_to_string(path) {
            Ok(text) => text,
            Err(err) => {
                errors.push(format!("{}: {err}", path.display()));
                continue;
            }
        };
        let parsed = toml::from_str::<toml::Value>(&text).ok();
        let name = candidate
            .names
            .get(path)
            .cloned()
            .or_else(|| opener_name_for(parsed.as_ref(), &candidate.key, &entries));
        let Some(name) = name else {
            errors.push(format!("{}: no matching opener", path.display()));
            continue;
        };
        let uses = uses_for(mime, &name, parsed.as_ref());
        let next = upsert_override(&text, mime, &uses);
        if next == text {
            continue;
        }
        match atomic_write(path, &next) {
            Ok(()) => updated += 1,
            Err(err) => errors.push(format!("{}: {err}", path.display())),
        }
    }

    // Keep the running copy in step with the file we just wrote.
    let memory_name = nnnyaz_path
        .as_ref()
        .and_then(|path| candidate.names.get(path))
        .cloned()
        .or_else(|| opener_name_for(doc.as_ref(), &candidate.key, &entries));
    if let Some(name) = memory_name {
        let uses = uses_for(mime, &name, doc.as_ref());
        prepend_rule(doc, mime, &uses);
    }

    // XDG associations are meaningful on Linux desktops; other Unix platforms
    // still get the config overrides without an `xdg-mime` error.
    if cfg!(target_os = "linux") {
        if let Some(id) = &candidate.desktop {
            match Command::new("xdg-mime")
                .args(["default", id, mime])
                .status()
            {
                Ok(status) if status.success() => xdg_updated = true,
                Ok(status) => errors.push(format!("xdg-mime default: {status}")),
                Err(err) => errors.push(format!("xdg-mime default: {err}")),
            }
        }
    }

    let message = format!("default for {mime}: {}", candidate.desc);
    if updated == 0 && !xdg_updated {
        errors.push("no config was updated".into());
    }
    if errors.is_empty() {
        Ok(message)
    } else {
        Err(format!(
            "{message} (updated {updated} config(s): {})",
            errors.join("; ")
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc(text: &str) -> Option<toml::Value> {
        toml::from_str(text).ok()
    }

    fn path(name: &str) -> PathBuf {
        PathBuf::from(name)
    }

    #[test]
    fn binary_key_strips_versions_and_punctuation() {
        assert_eq!(binary_key("/usr/bin/viewer-3.2"), "viewer");
        assert_eq!(binary_key("viewer_v2"), "viewer");
        assert_eq!(binary_key("org.example.viewer"), "orgexampleviewer");
    }

    #[test]
    fn desktop_id_for_matches_launchers_and_names() {
        let entries = BTreeMap::from([
            (
                "org.example.viewer.desktop".to_string(),
                "/usr/bin/viewer %s".to_string(),
            ),
            ("other.desktop".to_string(), "/usr/bin/other %s".to_string()),
        ]);
        assert_eq!(
            desktop_id_for(
                "desktop_org_example_viewer",
                "gtk-launch org.example.viewer.desktop %s",
                &entries
            ),
            Some("org.example.viewer.desktop".into())
        );
        assert_eq!(
            desktop_id_for(
                "custom-viewer",
                "gtk-launch org.example.viewer %s",
                &entries
            ),
            Some("org.example.viewer.desktop".into())
        );
        assert_eq!(
            desktop_id_for("viewer", "/usr/bin/viewer-3.2 %s", &entries),
            Some("org.example.viewer.desktop".into())
        );
    }

    #[test]
    fn collect_candidates_maps_each_config_name() {
        let entries = BTreeMap::from([(
            "org.example.viewer.desktop".to_string(),
            "/usr/bin/viewer %s".to_string(),
        )]);
        let configs = vec![
            (
                path("/cfg/nnnyaz/config.toml"),
                doc("[opener]\nviewer = { run = \"/usr/bin/viewer %s\", desc = \"Viewer\" }\n\n[open]\nprepend_rules = [{ mime = \"image/png\", use = [\"viewer\"] }]\n"),
            ),
            (
                path("/cfg/yazi/yazi.toml"),
                doc("[opener]\nother = { run = \"/usr/bin/viewer %s\", desc = \"Viewer\" }\n\n[open]\nrules = [{ mime = \"image/png\", use = [\"other\"] }]\n"),
            ),
        ];
        let found = collect_candidates("image/png", &entries, &configs);
        assert_eq!(found.len(), 1);
        assert_eq!(
            found[0].desktop.as_deref(),
            Some("org.example.viewer.desktop")
        );
        assert_eq!(
            found[0].names.get(&path("/cfg/nnnyaz/config.toml")),
            Some(&"viewer".to_string())
        );
        assert_eq!(
            found[0].names.get(&path("/cfg/yazi/yazi.toml")),
            Some(&"other".to_string())
        );
    }

    #[test]
    fn opener_name_for_falls_back_to_program_match() {
        let entries = BTreeMap::from([(
            "org.example.viewer.desktop".to_string(),
            "/usr/bin/viewer %s".to_string(),
        )]);
        let config = doc("[opener]\nwatcher = { run = \"/usr/bin/viewer-3.2 %s\" }\n");
        assert_eq!(
            opener_name_for(
                config.as_ref(),
                "desktop:org.example.viewer.desktop",
                &entries
            ),
            Some("watcher".into())
        );
    }

    #[test]
    fn uses_for_preserves_utility_openers() {
        let config = doc("[open]\nprepend_rules = [{ mime = \"image/jpeg\", \
             use = [\"viewer\", \"open\", \"reveal\", \"set-wallpaper\"] }]\n");
        assert_eq!(
            uses_for("image/jpeg", "chosen", config.as_ref()),
            vec![
                "chosen".to_string(),
                "viewer".to_string(),
                "open".to_string(),
                "reveal".to_string(),
                "set-wallpaper".to_string(),
            ]
        );
    }

    #[test]
    fn upsert_override_adds_and_replaces_one_rule() {
        let original =
            "[open]\nprepend_rules = [\n    { mime = \"text/plain\", use = [\"old\"] },\n]\n";
        let first = upsert_override(original, "image/png", &["viewer".into()]);
        assert!(first.contains(OVERRIDE_START));
        assert!(first.contains("mime = \"image/png\""));
        assert!(toml::from_str::<toml::Value>(&first).is_ok());

        let second = upsert_override(&first, "image/png", &["new".into()]);
        assert_eq!(second.matches("mime = \"image/png\"").count(), 1);
        assert!(second.contains("\"new\""));
        assert!(!second.contains("\"viewer\""));
        assert_eq!(second.matches(OVERRIDE_START).count(), 1);
    }

    #[test]
    fn upsert_override_uses_existing_rules_array() {
        let original = "[opener]\na = { run = \"a %s\" }\n\n[open]\nrules = [\n]\n";
        let next = upsert_override(original, "text/plain", &["a".into()]);
        let parsed: toml::Value = toml::from_str(&next).unwrap();
        let rules = parsed["open"]["rules"].as_array().unwrap();
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0]["use"].as_array().unwrap()[0].as_str(), Some("a"));
    }

    #[test]
    fn upsert_override_handles_an_inline_empty_rules_array() {
        let original = "[open]\nrules = []\n";
        let next = upsert_override(original, "text/plain", &["a".into()]);
        let parsed: toml::Value = toml::from_str(&next).unwrap();
        assert!(parsed["open"]["rules"].as_array().unwrap().is_empty());
        assert_eq!(parsed["open"]["prepend_rules"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn wildcard_matches_mime_patterns() {
        assert!(pattern_matches("image/*", "image/png"));
        assert!(pattern_matches("{image/png,image/jpeg}", "image/jpeg"));
        assert!(!pattern_matches("image/*", "text/plain"));
    }
}
