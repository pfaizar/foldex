//! On-demand, per-user Windows folder registration. Never called from rendering.
use serde::{Deserialize, Serialize};
use std::{
    ffi::{OsStr, OsString},
    path::{Path, PathBuf},
};

#[cfg(windows)]
mod win_e_hook;
#[cfg(windows)]
mod windows;

const BACKUP_KEY: &str = r"Software\Foldex\ExplorerIntegration";
const BACKUP_VALUE: &str = "RestoreV1";
const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const RUN_VALUE: &str = "Foldex";
const WIN_E_RUN_VALUE: &str = "Foldex.WinEHook";
const WIN_E_HOOK_BACKUP: &str = "WinEHookV1";
const CLASSES: &str = r"Software\Classes";
const WIN_E: &str =
    r"Software\Classes\CLSID\{52205fd8-5dfb-447d-801a-d0b52f2e83e1}\shell\opennewwindow\command";
const VERB: &str = "Foldex.Open";
const MAX_VALUE: usize = 64 * 1024;
const MAX_BACKUP: usize = 4 * 1024 * 1024;

/// Remove the quoting guard appended by our registry command, before normal
/// startup resolution. Verbatim paths must not be asked to resolve a fake dot.
pub(crate) fn folder_argument(argument: &OsStr) -> PathBuf {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::{OsStrExt, OsStringExt};
        let mut value: Vec<u16> = argument.encode_wide().collect();
        if value.ends_with(&[92, 46]) {
            value.truncate(value.len() - 2);
        }
        PathBuf::from(OsString::from_wide(&value))
    }
    #[cfg(not(windows))]
    {
        PathBuf::from(argument)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Status {
    pub enabled: bool,
    pub partial: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
struct Value {
    kind: u32,
    bytes: Vec<u8>,
}
impl Value {
    fn text(value: &str) -> Self {
        Self::wide(value.encode_utf16())
    }
    fn wide(value: impl Iterator<Item = u16>) -> Self {
        Self {
            kind: 1, // REG_SZ
            bytes: value.chain([0]).flat_map(u16::to_le_bytes).collect(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Change {
    key: String,
    name: String,
    previous: Option<Value>,
    applied: Value,
}
#[derive(Serialize, Deserialize)]
struct Backup {
    version: u32,
    changes: Vec<Change>,
    created: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct WinEHookBackup {
    version: u32,
    previous: Option<Value>,
    applied: Value,
}

trait Registry {
    fn read(&self, key: &str, name: &str) -> Result<Option<Value>, String>;
    fn exists(&self, key: &str) -> Result<bool, String>;
    fn write(&mut self, key: &str, name: &str, value: &Value) -> Result<(), String>;
    fn remove(&mut self, key: &str, name: &str) -> Result<(), String>;
    fn remove_empty_key(&mut self, key: &str) -> Result<(), String>;
}

#[cfg(windows)]
fn shell_path(path: &Path) -> OsString {
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    let mut value: Vec<u16> = path.as_os_str().encode_wide().collect();
    if value.starts_with(&[92, 92, 63, 92, 85, 78, 67, 92]) {
        value.drain(..8);
        value.splice(..0, [92, 92]);
    } else if value.starts_with(&[92, 92, 63, 92])
        && value.len() >= 7
        && matches!(value[4], 65..=90 | 97..=122)
        && value[5] == 58
    {
        value.drain(..4);
    }
    OsString::from_wide(&value)
}

#[cfg(windows)]
fn command(executable: &Path, folder: bool) -> Value {
    use std::os::windows::ffi::OsStrExt;
    let mut line = OsString::from("\"");
    line.push(shell_path(executable));
    // A final dot keeps a drive root's trailing slash away from the closing
    // quote. Windows resolves "C:\\." and "folder\." to the same directories.
    line.push(if folder {
        "\" --shell-open \"%1\\.\""
    } else {
        "\" --shell-home"
    });
    Value::wide(line.encode_wide())
}

fn win_e_hook_command(executable: &Path) -> Value {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        let mut line = OsString::from("\"");
        line.push(shell_path(executable));
        line.push("\" --win-e-hook");
        Value::wide(line.encode_wide())
    }
    #[cfg(not(windows))]
    {
        Value::text(&format!("\"{}\" --win-e-hook", executable.display()))
    }
}
#[cfg(not(windows))]
fn command(executable: &Path, folder: bool) -> Value {
    Value::text(&format!(
        "\"{}\" {}",
        executable.display(),
        if folder {
            "--shell-open \"%1\\.\""
        } else {
            "--shell-home"
        }
    ))
}

#[cfg(windows)]
fn autostart_command(executable: &Path) -> Value {
    use std::os::windows::ffi::OsStrExt;
    let mut line = OsString::from("\"");
    line.push(shell_path(executable));
    line.push("\" --background");
    Value::wide(line.encode_wide())
}
#[cfg(not(windows))]
fn autostart_command(executable: &Path) -> Value {
    Value::text(&format!("\"{}\" --background", executable.display()))
}

fn same_command(current: &Value, expected: &Value) -> bool {
    text_value(current)
        .ok()
        .zip(text_value(expected).ok())
        .is_some_and(|(current, expected)| current.eq_ignore_ascii_case(&expected))
}

fn inspect_autostart(registry: &impl Registry, executable: &Path) -> Result<bool, String> {
    let expected = autostart_command(executable);
    Ok(registry
        .read(RUN_KEY, RUN_VALUE)?
        .is_some_and(|current| same_command(&current, &expected)))
}

fn apply_autostart(
    registry: &mut impl Registry,
    executable: &Path,
    enabled: bool,
) -> Result<bool, String> {
    let expected = autostart_command(executable);
    if enabled {
        registry.write(RUN_KEY, RUN_VALUE, &expected)?;
    } else if let Some(current) = registry.read(RUN_KEY, RUN_VALUE)? {
        // Only remove the command this executable installed. A value owned by
        // another copy or application is left untouched.
        if same_command(&current, &expected) {
            registry.remove(RUN_KEY, RUN_VALUE)?;
        }
    }
    inspect_autostart(registry, executable)
}

fn plan(executable: &Path) -> Vec<Change> {
    let mut result = Vec::new();
    let mut add = |key: String, name: &str, applied: Value| {
        result.push(Change {
            key,
            name: name.into(),
            previous: None,
            applied,
        });
    };
    for class in ["Directory", "Drive"] {
        let shell = format!(r"{CLASSES}\{class}\shell");
        let verb = format!(r"{shell}\{VERB}");
        add(shell, "", Value::text(VERB));
        add(verb.clone(), "", Value::text("Open in Foldex"));
        add(verb.clone(), "MultiSelectModel", Value::text("Document"));
        add(format!(r"{verb}\command"), "", command(executable, true));
    }
    add(WIN_E.into(), "", command(executable, false));
    add(WIN_E.into(), "DelegateExecute", Value::text(""));
    result
}

fn prefixes(key: &str) -> Vec<String> {
    let mut result = Vec::new();
    let Some(rest) = key.strip_prefix(&format!(r"{CLASSES}\")) else {
        return result;
    };
    let mut path = CLASSES.to_owned();
    for part in rest.split('\\') {
        path.push('\\');
        path.push_str(part);
        result.push(path.clone());
    }
    result
}

fn load(registry: &impl Registry) -> Result<Option<Backup>, String> {
    let Some(value) = registry.read(BACKUP_KEY, BACKUP_VALUE)? else {
        return Ok(None);
    };
    if value.kind != 3 || value.bytes.len() > MAX_BACKUP {
        return Err("The saved Explorer integration backup is invalid.".into());
    }
    let backup: Backup = serde_json::from_slice(&value.bytes)
        .map_err(|_| "The saved Explorer integration backup could not be read.")?;
    let expected = plan(Path::new("Foldex.exe"));
    if backup.version != 1
        || backup.changes.len() != expected.len()
        || backup.created.len() > 64
        || !backup.changes.iter().zip(&expected).all(|(a, b)| {
            a.key == b.key
                && a.name == b.name
                && a.applied.kind == 1
                && a.applied.bytes.len() <= MAX_VALUE
                && a.previous
                    .as_ref()
                    .is_none_or(|p| p.bytes.len() <= MAX_VALUE)
        })
        || backup
            .created
            .iter()
            .any(|key| !expected.iter().any(|c| prefixes(&c.key).contains(key)))
    {
        return Err("The saved Explorer integration backup has unsupported contents.".into());
    }
    Ok(Some(backup))
}

fn inspect_associations(registry: &impl Registry) -> Result<Status, String> {
    let Some(backup) = load(registry)? else {
        return Ok(Status::default());
    };
    let mut matching = 0;
    for change in &backup.changes {
        matching += usize::from(
            registry.read(&change.key, &change.name)?.as_ref() == Some(&change.applied),
        );
    }
    Ok(Status {
        enabled: matching == backup.changes.len(),
        partial: matching > 0 && matching < backup.changes.len(),
    })
}

fn associations_point_to(registry: &impl Registry, executable: &Path) -> Result<bool, String> {
    let Some(backup) = load(registry)? else {
        return Ok(false);
    };
    let expected = command(executable, false);
    Ok(backup
        .changes
        .iter()
        .find(|change| change.key == WIN_E && change.name.is_empty())
        .is_some_and(|change| same_command(&change.applied, &expected)))
}

fn load_win_e_hook(registry: &impl Registry) -> Result<Option<WinEHookBackup>, String> {
    let Some(value) = registry.read(BACKUP_KEY, WIN_E_HOOK_BACKUP)? else {
        return Ok(None);
    };
    if value.kind != 3 || value.bytes.len() > MAX_VALUE {
        return Err("The saved Win+E helper backup is invalid.".into());
    }
    let backup: WinEHookBackup = serde_json::from_slice(&value.bytes)
        .map_err(|_| "The saved Win+E helper backup could not be read.")?;
    if backup.version != 1
        || backup.applied.kind != 1
        || backup.applied.bytes.len() > MAX_VALUE
        || backup
            .previous
            .as_ref()
            .is_some_and(|previous| previous.bytes.len() > MAX_VALUE)
    {
        return Err("The saved Win+E helper backup has unsupported contents.".into());
    }
    text_value(&backup.applied)?;
    Ok(Some(backup))
}

fn inspect_win_e_hook(registry: &impl Registry) -> Result<bool, String> {
    let Some(backup) = load_win_e_hook(registry)? else {
        return Ok(false);
    };
    Ok(registry.read(RUN_KEY, WIN_E_RUN_VALUE)?.as_ref() == Some(&backup.applied))
}

fn inspect(registry: &impl Registry) -> Result<Status, String> {
    let mut status = inspect_associations(registry)?;
    let hook_enabled = inspect_win_e_hook(registry)?;
    if status.enabled && !hook_enabled {
        status.enabled = false;
        status.partial = true;
    } else if hook_enabled && !status.enabled {
        status.partial = true;
    }
    Ok(status)
}

fn snapshot_value(
    registry: &mut impl Registry,
    key: &str,
    name: &str,
    value: &Option<Value>,
) -> Result<(), String> {
    if let Some(value) = value {
        registry.write(key, name, value)
    } else {
        registry.remove(key, name)
    }
}

fn restore_win_e_hook_snapshot(
    registry: &mut impl Registry,
    backup: &Option<Value>,
    run: &Option<Value>,
) -> Result<(), String> {
    snapshot_value(registry, BACKUP_KEY, WIN_E_HOOK_BACKUP, backup)?;
    snapshot_value(registry, RUN_KEY, WIN_E_RUN_VALUE, run)
}

fn apply_win_e_hook(
    registry: &mut impl Registry,
    executable: &Path,
    enabled: bool,
) -> Result<bool, String> {
    let current = registry.read(RUN_KEY, WIN_E_RUN_VALUE)?;
    let backup = load_win_e_hook(registry)?;
    let expected = win_e_hook_command(executable);
    if enabled {
        let previous = match backup {
            Some(backup) => {
                if current != Some(backup.applied.clone()) && current != backup.previous {
                    return Err("A different startup command owns the Win+E helper entry.".into());
                }
                backup.previous
            }
            None => current.clone(),
        };
        let backup = WinEHookBackup {
            version: 1,
            previous,
            applied: expected.clone(),
        };
        let bytes = serde_json::to_vec(&backup).map_err(|error| error.to_string())?;
        let old_backup = registry.read(BACKUP_KEY, WIN_E_HOOK_BACKUP)?;
        registry.write(BACKUP_KEY, WIN_E_HOOK_BACKUP, &Value { kind: 3, bytes })?;
        if current.as_ref() != Some(&expected) {
            if let Err(error) = registry.write(RUN_KEY, WIN_E_RUN_VALUE, &expected) {
                restore_win_e_hook_snapshot(registry, &old_backup, &current)?;
                return Err(error);
            }
        }
        inspect_win_e_hook(registry)
    } else {
        if let Some(backup) = backup {
            if current.as_ref() == Some(&backup.applied) {
                if let Some(previous) = &backup.previous {
                    registry.write(RUN_KEY, WIN_E_RUN_VALUE, previous)?;
                } else {
                    registry.remove(RUN_KEY, WIN_E_RUN_VALUE)?;
                }
            }
            registry.remove(BACKUP_KEY, WIN_E_HOOK_BACKUP)?;
        } else if current.as_ref() == Some(&expected) {
            registry.remove(RUN_KEY, WIN_E_RUN_VALUE)?;
        }
        inspect_win_e_hook(registry)
    }
}

fn foreign_win_e(registry: &impl Registry, changes: &[Change]) -> Result<bool, String> {
    for change in changes.iter().filter(|change| change.key == WIN_E) {
        let current = registry.read(&change.key, &change.name)?;
        // Applied/previous mixtures can be an interrupted installation. A value
        // outside both states belongs to a later editor/manager; preserve the
        // command and DelegateExecute together because they form one endpoint.
        if current.as_ref() != Some(&change.applied) && current != change.previous {
            return Ok(true);
        }
    }
    Ok(false)
}

fn restore(registry: &mut impl Registry, backup: &Backup) -> Result<(), String> {
    let preserve_win_e = foreign_win_e(registry, &backup.changes)?;
    for change in backup.changes.iter().rev() {
        if preserve_win_e && change.key == WIN_E {
            continue;
        }
        // Preserve choices made by another application after Foldex was enabled.
        if registry.read(&change.key, &change.name)?.as_ref() == Some(&change.applied) {
            if let Some(previous) = &change.previous {
                registry.write(&change.key, &change.name, previous)?;
            } else {
                registry.remove(&change.key, &change.name)?;
            }
        }
    }
    let mut keys = backup.created.clone();
    keys.sort_by_key(|key| std::cmp::Reverse(key.len()));
    for key in keys {
        registry.remove_empty_key(&key)?;
    }
    Ok(())
}

fn apply(registry: &mut impl Registry, executable: &Path, enabled: bool) -> Result<Status, String> {
    let old = load(registry)?;
    if !enabled {
        if let Some(backup) = old {
            restore(registry, &backup)?;
            registry.remove(BACKUP_KEY, BACKUP_VALUE)?;
        }
        return inspect_associations(registry);
    }
    let mut changes = plan(executable);
    let win_e_changed = if let Some(old) = &old {
        foreign_win_e(registry, &old.changes)?
    } else {
        false
    };
    let mut immediate = Vec::new();
    let mut newly_created = Vec::new();
    let mut created = old.as_ref().map_or_else(Vec::new, |b| b.created.clone());
    for change in &mut changes {
        let current = registry.read(&change.key, &change.name)?;
        if current
            .as_ref()
            .is_some_and(|value| value.bytes.len() > MAX_VALUE)
            || change.applied.bytes.len() > MAX_VALUE
        {
            return Err("An Explorer registration value exceeds the supported size.".into());
        }
        immediate.push(Change {
            key: change.key.clone(),
            name: change.name.clone(),
            previous: current.clone(),
            applied: change.applied.clone(),
        });
        change.previous = old
            .as_ref()
            .and_then(|b| {
                b.changes
                    .iter()
                    .find(|c| c.key == change.key && c.name == change.name)
            })
            .filter(|previous| {
                current.as_ref() == Some(&previous.applied)
                    && !(win_e_changed && change.key == WIN_E)
            })
            .map_or(current, |previous| previous.previous.clone());
        for key in prefixes(&change.key) {
            if !registry.exists(&key)? {
                if !newly_created.contains(&key) {
                    newly_created.push(key.clone());
                }
                if !created.contains(&key) {
                    created.push(key);
                }
            }
        }
    }
    let backup = Backup {
        version: 1,
        changes,
        created,
    };
    let bytes = serde_json::to_vec(&backup).map_err(|e| e.to_string())?;
    if bytes.len() > MAX_BACKUP {
        return Err("Explorer integration backup exceeds its size limit.".into());
    }
    // Persist recovery data before changing any shell association.
    registry.write(BACKUP_KEY, BACKUP_VALUE, &Value { kind: 3, bytes })?;
    for change in &backup.changes {
        if let Err(error) = registry.write(&change.key, &change.name, &change.applied) {
            let rollback = Backup {
                version: 1,
                changes: immediate,
                created: newly_created,
            };
            return match restore(registry, &rollback).and_then(|()| {
                if let Some(old) = &old {
                    registry.write(
                        BACKUP_KEY,
                        BACKUP_VALUE,
                        &Value {
                            kind: 3,
                            bytes: serde_json::to_vec(old).map_err(|e| e.to_string())?,
                        },
                    )
                } else {
                    registry.remove(BACKUP_KEY, BACKUP_VALUE)
                }
            }) {
                Ok(()) => Err(error),
                Err(rollback) => Err(format!("{error} Restore was incomplete: {rollback}")),
            };
        }
    }
    inspect_associations(registry)
}

#[cfg(windows)]
pub fn run(enabled: Option<bool>) -> Result<Status, String> {
    let _guard = windows::RegistrationLock::acquire()?;
    let mut registry = windows::UserRegistry::default();
    let executable = std::env::current_exe().map_err(|e| e.to_string())?;
    let executable = std::fs::canonicalize(&executable).unwrap_or(executable);
    let result = match enabled {
        Some(true) => {
            let old_hook_backup = registry.read(BACKUP_KEY, WIN_E_HOOK_BACKUP)?;
            let old_hook_run = registry.read(RUN_KEY, WIN_E_RUN_VALUE)?;
            apply_win_e_hook(&mut registry, &executable, true)?;
            match apply(&mut registry, &executable, true) {
                Ok(associations) if associations.enabled => {
                    win_e_hook::start(&executable)?;
                    inspect(&registry)
                }
                Ok(status) => {
                    restore_win_e_hook_snapshot(&mut registry, &old_hook_backup, &old_hook_run)?;
                    Ok(status)
                }
                Err(error) => {
                    restore_win_e_hook_snapshot(&mut registry, &old_hook_backup, &old_hook_run)?;
                    Err(error)
                }
            }
        }
        Some(false) => {
            let associations = apply(&mut registry, &executable, false)?;
            let hook_result = apply_win_e_hook(&mut registry, &executable, false);
            win_e_hook::stop();
            hook_result
                .map(|_| associations)
                .and_then(|_| inspect(&registry))
        }
        None => inspect(&registry),
    };
    if enabled.is_some() {
        windows::notify();
    }
    result
}
#[cfg(not(windows))]
pub fn run(_: Option<bool>) -> Result<Status, String> {
    Err("Default file explorer integration is available on Windows.".into())
}

/// Keep older integrations working after Windows stops honoring the Win+E
/// registry endpoint. Called only by the primary app, never by auxiliary windows.
pub fn ensure_runtime() -> Result<(), String> {
    #[cfg(windows)]
    {
        let _guard = windows::RegistrationLock::acquire()?;
        let mut registry = windows::UserRegistry::default();
        if !inspect_associations(&registry)?.enabled {
            return Ok(());
        }
        let executable = std::env::current_exe().map_err(|error| error.to_string())?;
        let executable = std::fs::canonicalize(&executable).unwrap_or(executable);
        if !associations_point_to(&registry, &executable)? {
            return Ok(());
        }
        if !apply(&mut registry, &executable, true)?.enabled {
            return Ok(());
        }
        apply_win_e_hook(&mut registry, &executable, true)?;
        win_e_hook::start(&executable)?;
        windows::notify();
    }
    Ok(())
}

pub fn run_win_e_hook() -> Result<(), String> {
    #[cfg(windows)]
    {
        if win_e_hook_enabled()? {
            win_e_hook::run()
        } else {
            Ok(())
        }
    }
    #[cfg(not(windows))]
    {
        Ok(())
    }
}

#[cfg(windows)]
fn win_e_hook_enabled() -> Result<bool, String> {
    let _guard = windows::RegistrationLock::acquire()?;
    inspect(&windows::UserRegistry::default()).map(|status| status.enabled)
}

#[cfg(windows)]
pub fn autostart(enabled: Option<bool>) -> Result<bool, String> {
    let _guard = windows::RegistrationLock::acquire()?;
    let mut registry = windows::UserRegistry::default();
    let executable = std::env::current_exe().map_err(|e| e.to_string())?;
    let executable = std::fs::canonicalize(&executable).unwrap_or(executable);
    match enabled {
        Some(enabled) => apply_autostart(&mut registry, &executable, enabled),
        None => inspect_autostart(&registry, &executable),
    }
}
#[cfg(not(windows))]
pub fn autostart(_: Option<bool>) -> Result<bool, String> {
    Err("Start with Windows is available on Windows.".into())
}

fn text_value(value: &Value) -> Result<String, String> {
    if !matches!(value.kind, 1 | 2) || value.bytes.len() % 2 != 0 || value.bytes.len() > MAX_VALUE {
        return Err("An installer registry value has an unsupported format".into());
    }
    let units: Vec<u16> = value
        .bytes
        .chunks_exact(2)
        .map(|bytes| u16::from_le_bytes([bytes[0], bytes[1]]))
        .collect();
    let units = units.strip_suffix(&[0]).unwrap_or(&units);
    if units.contains(&0) {
        return Err("An installer registry value contains an embedded null".into());
    }
    String::from_utf16(units).map_err(|error| error.to_string())
}

fn same_directory(a: &str, b: &str) -> bool {
    let normalize = |value: &str| {
        let value = value.trim().trim_matches('"').trim_end_matches('\\');
        value.strip_prefix(r"\\?\").unwrap_or(value).to_lowercase()
    };
    normalize(a) == normalize(b)
}

fn uninstall_with(registry: &mut impl Registry, executable: &Path) -> Result<(), String> {
    if let Some(backup) = load(registry)? {
        let expected = plan(executable);
        // Constant shell values are shared across copies. Only an executable
        // command proves this backup belongs to the copy being uninstalled.
        if backup.changes.iter().any(|change| {
            change.name.is_empty()
                && change.key.ends_with("\\command")
                && expected.iter().any(|own| {
                    own.key == change.key
                        && (own.applied == change.applied
                            || text_value(&own.applied)
                                .ok()
                                .zip(text_value(&change.applied).ok())
                                .is_some_and(|(a, b)| a.to_lowercase() == b.to_lowercase()))
                })
        }) {
            restore(registry, &backup)?;
            registry.remove(BACKUP_KEY, BACKUP_VALUE)?;
        }
    }
    if load_win_e_hook(registry)?
        .is_some_and(|backup| same_command(&backup.applied, &win_e_hook_command(executable)))
    {
        apply_win_e_hook(registry, executable, false)?;
    }
    const INSTALLER: &str = r"Software\Foldex\Installer";
    if let Some(owned) = registry.read(INSTALLER, "OwnedPath")? {
        let owned = text_value(&owned)?;
        let directory = executable
            .parent()
            .ok_or("Missing installation directory")?
            .to_string_lossy();
        if same_directory(&owned, &directory) {
            if let Some(mut path) = registry.read("Environment", "Path")? {
                let original = text_value(&path)?;
                let remaining = original
                    .split(';')
                    .filter(|part| !same_directory(part, &owned))
                    .collect::<Vec<_>>()
                    .join(";");
                if original != remaining {
                    // Preserve REG_SZ / REG_EXPAND_SZ and every unrelated segment.
                    path.bytes = Value::text(&remaining).bytes;
                    registry.write("Environment", "Path", &path)?;
                }
            }
            registry.remove(INSTALLER, "OwnedPath")?;
            registry.remove_empty_key(INSTALLER)?;
        }
    }
    // Only remove the login entry when it still points at this installation.
    let expected = autostart_command(executable);
    if let Some(current) = registry.read(RUN_KEY, RUN_VALUE)?
        && same_command(&current, &expected)
    {
        registry.remove(RUN_KEY, RUN_VALUE)?;
    }
    Ok(())
}

#[cfg(windows)]
pub fn uninstall() -> Result<(), String> {
    let _guard = windows::RegistrationLock::acquire()?;
    let executable = std::env::current_exe().map_err(|error| error.to_string())?;
    let executable = std::fs::canonicalize(&executable).unwrap_or(executable);
    let mut registry = windows::UserRegistry::default();
    let owns_hook = load_win_e_hook(&registry)?
        .is_some_and(|backup| same_command(&backup.applied, &win_e_hook_command(&executable)));
    let result = uninstall_with(&mut registry, &executable);
    if result.is_ok() && owns_hook {
        win_e_hook::stop();
    }
    windows::notify();
    result
}
#[cfg(not(windows))]
pub fn uninstall() -> Result<(), String> {
    Err("Uninstall is available on Windows".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{BTreeMap, BTreeSet};

    #[test]
    fn autostart_round_trip_writes_a_quiet_login_command_and_removes_only_its_own_value() {
        let mut registry = MemoryRegistry::default();
        let executable = Path::new(r"C:\Program Space\Foldex.exe");
        assert!(!inspect_autostart(&registry, executable).unwrap());
        assert!(apply_autostart(&mut registry, executable, true).unwrap());
        let value = registry.read(RUN_KEY, RUN_VALUE).unwrap().unwrap();
        assert_eq!(
            text_value(&value).unwrap(),
            r#""C:\Program Space\Foldex.exe" --background"#
        );
        assert!(!apply_autostart(&mut registry, executable, false).unwrap());
        assert!(registry.read(RUN_KEY, RUN_VALUE).unwrap().is_none());

        let foreign = Value::text(r#""C:\Other\Foldex.exe" --background"#);
        registry.write(RUN_KEY, RUN_VALUE, &foreign).unwrap();
        assert!(!apply_autostart(&mut registry, executable, false).unwrap());
        assert_eq!(registry.read(RUN_KEY, RUN_VALUE).unwrap(), Some(foreign));
    }

    #[test]
    fn uninstall_removes_its_autostart_entry_but_preserves_a_foreign_one() {
        let mut registry = MemoryRegistry::default();
        let executable = Path::new(r"C:\Apps\Foldex.exe");
        apply_autostart(&mut registry, executable, true).unwrap();
        uninstall_with(&mut registry, executable).unwrap();
        assert!(registry.read(RUN_KEY, RUN_VALUE).unwrap().is_none());

        let foreign = Value::text(r#""C:\Other\Foldex.exe" --background"#);
        registry.write(RUN_KEY, RUN_VALUE, &foreign).unwrap();
        uninstall_with(&mut registry, executable).unwrap();
        assert_eq!(registry.read(RUN_KEY, RUN_VALUE).unwrap(), Some(foreign));
    }

    #[test]
    fn uninstall_owns_commands_even_when_the_executable_was_launched_with_different_case() {
        let mut registry = MemoryRegistry::default();
        apply(&mut registry, Path::new("C:/Apps/foldex.exe"), true).unwrap();
        uninstall_with(&mut registry, Path::new("C:/Apps/Foldex.exe")).unwrap();
        assert!(registry.read(BACKUP_KEY, BACKUP_VALUE).unwrap().is_none());
        assert!(!inspect(&registry).unwrap().enabled);
        assert!(same_directory(r"\\?\C:\Apps\Foldex", r"c:\apps\foldex\"));
    }

    #[test]
    fn uninstall_removes_only_owned_path_segments_and_preserves_registry_type() {
        for kind in [1, 2] {
            let mut registry = MemoryRegistry::default();
            let mut path = Value::text("%TOOLS%;C:/Apps;C:/Unrelated;;");
            path.kind = kind;
            registry.write("Environment", "Path", &path).unwrap();
            registry
                .write(
                    r"Software\Foldex\Installer",
                    "OwnedPath",
                    &Value::text("C:/Apps"),
                )
                .unwrap();
            uninstall_with(&mut registry, Path::new("C:/Apps/Foldex.exe")).unwrap();
            let remaining = registry.read("Environment", "Path").unwrap().unwrap();
            assert_eq!(remaining.kind, kind);
            assert_eq!(text_value(&remaining).unwrap(), "%TOOLS%;C:/Unrelated;;");
            assert!(
                registry
                    .read(r"Software\Foldex\Installer", "OwnedPath")
                    .unwrap()
                    .is_none()
            );
        }
    }

    #[test]
    fn uninstall_preserves_a_preexisting_unowned_path_entry() {
        let mut registry = MemoryRegistry::default();
        let path = Value::text("C:/Apps;C:/Other");
        registry.write("Environment", "Path", &path).unwrap();
        uninstall_with(&mut registry, Path::new("C:/Apps/Foldex.exe")).unwrap();
        assert_eq!(registry.read("Environment", "Path").unwrap(), Some(path));
    }

    #[test]
    fn uninstall_does_not_restore_another_copys_explorer_backup() {
        let mut registry = MemoryRegistry::default();
        apply(&mut registry, Path::new("C:/Portable/Foldex.exe"), true).unwrap();
        let before = registry.read(BACKUP_KEY, BACKUP_VALUE).unwrap();
        uninstall_with(&mut registry, Path::new("C:/Installed/Foldex.exe")).unwrap();
        assert_eq!(registry.read(BACKUP_KEY, BACKUP_VALUE).unwrap(), before);
        assert!(inspect_associations(&registry).unwrap().enabled);
    }

    #[test]
    fn uninstall_restores_its_backup_but_preserves_later_foreign_commands() {
        let mut registry = MemoryRegistry::default();
        let executable = Path::new("C:/Apps/Foldex.exe");
        apply(&mut registry, executable, true).unwrap();
        let foreign = Value::text("another explorer command");
        registry.write(WIN_E, "", &foreign).unwrap();
        uninstall_with(&mut registry, executable).unwrap();
        assert_eq!(registry.read(WIN_E, "").unwrap(), Some(foreign));
        assert!(registry.read(BACKUP_KEY, BACKUP_VALUE).unwrap().is_none());
    }

    #[test]
    fn malformed_path_aborts_cleanup_without_losing_ownership() {
        let mut registry = MemoryRegistry::default();
        registry
            .write(
                "Environment",
                "Path",
                &Value {
                    kind: 3,
                    bytes: vec![1],
                },
            )
            .unwrap();
        registry
            .write(
                r"Software\Foldex\Installer",
                "OwnedPath",
                &Value::text("C:/Apps"),
            )
            .unwrap();
        assert!(uninstall_with(&mut registry, Path::new("C:/Apps/Foldex.exe")).is_err());
        assert!(
            registry
                .read(r"Software\Foldex\Installer", "OwnedPath")
                .unwrap()
                .is_some()
        );
    }
    #[derive(Default)]
    struct MemoryRegistry {
        values: BTreeMap<(String, String), Value>,
        keys: BTreeSet<String>,
        fail_after: Option<usize>,
    }
    impl Registry for MemoryRegistry {
        fn read(&self, key: &str, name: &str) -> Result<Option<Value>, String> {
            Ok(self.values.get(&(key.into(), name.into())).cloned())
        }
        fn exists(&self, key: &str) -> Result<bool, String> {
            Ok(self.keys.contains(key))
        }
        fn write(&mut self, key: &str, name: &str, value: &Value) -> Result<(), String> {
            if let Some(left) = &mut self.fail_after {
                if *left == 0 {
                    self.fail_after = None;
                    return Err("Injected registry write failure".into());
                }
                *left -= 1;
            }
            self.keys.insert(key.into());
            for prefix in prefixes(key) {
                self.keys.insert(prefix);
            }
            self.values.insert((key.into(), name.into()), value.clone());
            Ok(())
        }
        fn remove(&mut self, key: &str, name: &str) -> Result<(), String> {
            self.values.remove(&(key.into(), name.into()));
            Ok(())
        }
        fn remove_empty_key(&mut self, key: &str) -> Result<(), String> {
            if !self.values.keys().any(|(k, _)| k == key)
                && !self.keys.iter().any(|k| k.starts_with(&format!(r"{key}\")))
            {
                self.keys.remove(key);
            }
            Ok(())
        }
    }
    fn preexisting() -> MemoryRegistry {
        let mut r = MemoryRegistry::default();
        r.write(
            r"Software\Classes\Directory\shell",
            "",
            &Value::text("Other.Explorer"),
        )
        .unwrap();
        r.write(
            WIN_E,
            "DelegateExecute",
            &Value {
                kind: 2,
                bytes: vec![1, 0, 9, 0, 0, 0],
            },
        )
        .unwrap();
        r
    }
    #[cfg(windows)]
    #[test]
    fn shell_argument_guard_preserves_raw_root_unc_and_verbatim_paths() {
        for (given, expected) in [
            (r"C:\\.", r"C:\"),
            (r"C:\Folder Space\東京\.", r"C:\Folder Space\東京"),
            (r"\\server\share\.", r"\\server\share"),
            (r"\\?\C:\ends.\.", r"\\?\C:\ends."),
            (r"\\?\UNC\server\share\.", r"\\?\UNC\server\share"),
        ] {
            assert_eq!(
                folder_argument(OsStr::new(given)).as_os_str(),
                OsStr::new(expected)
            );
        }
        use std::os::windows::ffi::OsStringExt;
        let raw = OsString::from_wide(&[67, 58, 92, 0xd800, 92, 46]);
        assert_eq!(
            folder_argument(&raw).as_os_str(),
            OsString::from_wide(&[67, 58, 92, 0xd800])
        );
    }
    #[test]
    fn disabling_restores_exact_previous_values_and_absence() {
        let mut r = preexisting();
        let values = r.values.clone();
        let keys = r.keys.clone();
        assert!(
            apply(&mut r, Path::new(r"C:\Program Space\Foldex.exe"), true)
                .unwrap()
                .enabled
        );
        assert_eq!(
            apply(&mut r, Path::new("unused"), false).unwrap(),
            Status::default()
        );
        assert_eq!(r.values, values);
        assert!(
            r.keys
                .iter()
                .filter(|k| k.starts_with(CLASSES))
                .all(|k| keys.contains(k))
        );
    }
    #[test]
    fn failed_enable_rolls_back_and_preserves_other_app_changes() {
        let mut r = preexisting();
        let before = r.values.clone();
        r.fail_after = Some(5);
        assert!(apply(&mut r, Path::new("Foldex.exe"), true).is_err());
        assert_eq!(r.values, before);
        apply(&mut r, Path::new("Foldex.exe"), true).unwrap();
        let key = r"Software\Classes\Directory\shell";
        r.write(key, "", &Value::text("Newer.Explorer")).unwrap();
        let newer = Value::text(r#""C:\Other\Explorer.exe""#);
        r.write(WIN_E, "", &newer).unwrap();
        assert!(inspect(&r).unwrap().partial);
        apply(&mut r, Path::new("unused"), false).unwrap();
        assert_eq!(
            r.read(key, "").unwrap(),
            Some(Value::text("Newer.Explorer"))
        );
        assert_eq!(r.read(WIN_E, "").unwrap(), Some(newer));
        assert_eq!(
            r.read(WIN_E, "DelegateExecute").unwrap(),
            Some(Value::text(""))
        );
    }
    #[test]
    fn a_later_win_e_handler_becomes_the_new_restore_point() {
        let mut r = preexisting();
        apply(&mut r, Path::new("Foldex.exe"), true).unwrap();
        let newer = Value::text(r#""C:\Other\Explorer.exe""#);
        r.write(WIN_E, "", &newer).unwrap();
        apply(&mut r, Path::new("New-Foldex.exe"), true).unwrap();
        apply(&mut r, Path::new("unused"), false).unwrap();
        assert_eq!(r.read(WIN_E, "").unwrap(), Some(newer));
        assert_eq!(
            r.read(WIN_E, "DelegateExecute").unwrap(),
            Some(Value::text(""))
        );
    }
    #[test]
    fn failure_between_win_e_values_restores_the_original_endpoint() {
        let mut r = preexisting();
        let original = r.values.clone();
        r.fail_after = Some(10);
        assert!(apply(&mut r, Path::new("Foldex.exe"), true).is_err());
        assert_eq!(r.values, original);
    }
    #[test]
    fn updating_the_executable_keeps_the_original_restore_point() {
        let mut r = preexisting();
        let original = r.values.clone();
        apply(&mut r, Path::new(r"C:\Old\Foldex.exe"), true).unwrap();
        apply(&mut r, Path::new(r"C:\New\Foldex.exe"), true).unwrap();
        apply(&mut r, Path::new("unused"), false).unwrap();
        assert_eq!(r.values, original);
    }
    #[test]
    fn a_failed_update_preserves_the_active_registration_and_its_backup() {
        let mut r = preexisting();
        apply(&mut r, Path::new(r"C:\Old\Foldex.exe"), true).unwrap();
        let before = r.values.clone();
        r.fail_after = Some(6);
        assert!(apply(&mut r, Path::new(r"C:\New\Foldex.exe"), true).is_err());
        assert_eq!(r.values, before);
        assert!(inspect_associations(&r).unwrap().enabled);
    }

    #[test]
    fn win_e_helper_startup_registration_restores_the_previous_value() {
        let mut registry = MemoryRegistry::default();
        let executable = Path::new(r"C:\Program Space\Foldex.exe");
        let previous = Value::text(r#""C:\Other\Manager.exe" --background"#);
        registry.write(RUN_KEY, WIN_E_RUN_VALUE, &previous).unwrap();

        assert!(apply_win_e_hook(&mut registry, executable, true).unwrap());
        let active = registry.read(RUN_KEY, WIN_E_RUN_VALUE).unwrap().unwrap();
        assert_eq!(
            text_value(&active).unwrap(),
            r#""C:\Program Space\Foldex.exe" --win-e-hook"#
        );
        assert!(inspect_win_e_hook(&registry).unwrap());

        assert!(!apply_win_e_hook(&mut registry, executable, false).unwrap());
        assert_eq!(
            registry.read(RUN_KEY, WIN_E_RUN_VALUE).unwrap(),
            Some(previous)
        );
        assert!(
            registry
                .read(BACKUP_KEY, WIN_E_HOOK_BACKUP)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn win_e_helper_update_keeps_the_original_startup_restore_point() {
        let mut registry = MemoryRegistry::default();
        let old = Path::new(r"C:\Old\Foldex.exe");
        let new = Path::new(r"C:\New\Foldex.exe");
        let previous = Value::text(r#""C:\Other\Manager.exe" --background"#);
        registry.write(RUN_KEY, WIN_E_RUN_VALUE, &previous).unwrap();

        apply_win_e_hook(&mut registry, old, true).unwrap();
        apply_win_e_hook(&mut registry, new, true).unwrap();
        assert_eq!(
            text_value(&registry.read(RUN_KEY, WIN_E_RUN_VALUE).unwrap().unwrap()).unwrap(),
            r#""C:\New\Foldex.exe" --win-e-hook"#
        );
        apply_win_e_hook(&mut registry, new, false).unwrap();
        assert_eq!(
            registry.read(RUN_KEY, WIN_E_RUN_VALUE).unwrap(),
            Some(previous)
        );
    }

    #[test]
    fn win_e_helper_refuses_a_command_changed_after_registration() {
        let mut registry = MemoryRegistry::default();
        let executable = Path::new(r"C:\Program Space\Foldex.exe");
        apply_win_e_hook(&mut registry, executable, true).unwrap();
        let foreign = Value::text(r#""C:\Other\Manager.exe" --custom"#);
        registry.write(RUN_KEY, WIN_E_RUN_VALUE, &foreign).unwrap();

        assert!(apply_win_e_hook(&mut registry, executable, true).is_err());
        assert_eq!(
            registry.read(RUN_KEY, WIN_E_RUN_VALUE).unwrap(),
            Some(foreign)
        );
    }

    #[test]
    fn win_e_helper_preserves_a_later_startup_command_on_disable() {
        let mut registry = MemoryRegistry::default();
        let executable = Path::new(r"C:\Apps\Foldex.exe");
        apply_win_e_hook(&mut registry, executable, true).unwrap();
        let foreign = Value::text(r#""C:\Other\Manager.exe" --later"#);
        registry.write(RUN_KEY, WIN_E_RUN_VALUE, &foreign).unwrap();

        assert!(!apply_win_e_hook(&mut registry, executable, false).unwrap());
        assert_eq!(
            registry.read(RUN_KEY, WIN_E_RUN_VALUE).unwrap(),
            Some(foreign)
        );
        assert!(
            registry
                .read(BACKUP_KEY, WIN_E_HOOK_BACKUP)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn full_integration_status_requires_the_win_e_helper_for_new_windows_builds() {
        let mut registry = preexisting();
        let executable = Path::new(r"C:\Apps\Foldex.exe");
        assert!(apply(&mut registry, executable, true).unwrap().enabled);
        assert_eq!(
            inspect(&registry).unwrap(),
            Status {
                enabled: false,
                partial: true,
            }
        );
        apply_win_e_hook(&mut registry, executable, true).unwrap();
        assert_eq!(
            inspect(&registry).unwrap(),
            Status {
                enabled: true,
                partial: false,
            }
        );
    }
    #[test]
    fn untrusted_backup_cannot_target_arbitrary_registry_keys() {
        let mut r = preexisting();
        apply(&mut r, Path::new("Foldex.exe"), true).unwrap();
        let mut backup = load(&r).unwrap().unwrap();
        backup.changes[0].key = r"Software\Microsoft\Windows\CurrentVersion\Run".into();
        r.write(
            BACKUP_KEY,
            BACKUP_VALUE,
            &Value {
                kind: 3,
                bytes: serde_json::to_vec(&backup).unwrap(),
            },
        )
        .unwrap();
        let before = r.values.clone();
        assert!(apply(&mut r, Path::new("unused"), false).is_err());
        assert_eq!(r.values, before);
    }
}
