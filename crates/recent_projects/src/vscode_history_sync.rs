use std::{
    collections::{BTreeSet, HashSet},
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use anyhow::{Context as _, Result, anyhow};
use chrono::{DateTime, Duration, Utc};
use db::sqlez::connection::Connection;
use gpui::{App, PromptLevel};
use percent_encoding::{AsciiSet, CONTROLS, percent_decode_str, utf8_percent_encode};
use remote::{RemoteConnectionOptions, SshConnectionOptions, WslConnectionOptions};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use settings::{RemoteProject, RemoteSettingsContent, Settings as _, SshConnection, WslConnection};
use url::Url;
use workspace::{
    PathList, RecentWorkspace, RecentWorkspaceImport, SerializedWorkspaceLocation, Toast,
    Workspace, WorkspaceDb, notifications::NotificationId, with_active_or_new_workspace,
};
use zed_actions::{
    ExportVsCodeHistory, ImportVsCodeHistory, SyncVsCodeHistory, VsCodeHistorySyncMode,
};

use crate::RemoteSettings;

const VSCODE_HISTORY_KEY: &str = "history.recentlyOpenedPathsList";
const URI_PATH_ENCODE_SET: &AsciiSet = &CONTROLS
    .add(b' ')
    .add(b'"')
    .add(b'#')
    .add(b'%')
    .add(b'<')
    .add(b'>')
    .add(b'?')
    .add(b'`')
    .add(b'{')
    .add(b'}');
const VSCODE_PROCESS_NAMES: &[&str] = &["Code"];
const VSCODE_INSIDERS_PROCESS_NAMES: &[&str] = &["Code - Insiders", "Code - Insiders Helper"];
const VSCODIUM_PROCESS_NAMES: &[&str] = &["VSCodium", "VSCodium Helper"];

pub fn init(cx: &mut App) {
    cx.on_action(|sync_history: &SyncVsCodeHistory, cx| {
        sync_vscode_history(sync_history.mode.unwrap_or_default(), cx);
    })
    .on_action(|_: &ImportVsCodeHistory, cx| {
        sync_vscode_history(VsCodeHistorySyncMode::Import, cx);
    })
    .on_action(|_: &ExportVsCodeHistory, cx| {
        sync_vscode_history(VsCodeHistorySyncMode::Export, cx);
    });
}

fn sync_vscode_history(mode: VsCodeHistorySyncMode, cx: &mut App) {
    with_active_or_new_workspace(cx, move |workspace, window, cx| {
        let db = WorkspaceDb::global(cx);
        let app_state = workspace.app_state().clone();
        let fs = app_state.fs.clone();
        let ssh_connections = RemoteSettings::get_global(cx)
            .ssh_connections()
            .collect::<Vec<_>>();
        let wsl_connections = RemoteSettings::get_global(cx)
            .wsl_connections()
            .collect::<Vec<_>>();

        cx.spawn_in(window, async move |workspace, cx| {
            let stores = discover_vscode_history_stores();
            let Some(store) = select_store(stores, cx).await else {
                return;
            };

            let recent_workspaces = match db.recent_project_workspaces(fs.as_ref()).await {
                Ok(workspaces) => workspaces,
                Err(err) => {
                    show_error("Failed to read Zed recent projects", &err, cx).await;
                    return;
                }
            };

            let zed_snapshot = zed_snapshot(&recent_workspaces, ssh_connections, wsl_connections);
            let vscode_snapshot = match read_vscode_history(&store) {
                Ok(snapshot) => snapshot,
                Err(err) => {
                    show_error("Failed to read VS Code history", &err, cx).await;
                    return;
                }
            };
            let plan = build_sync_plan(mode, &zed_snapshot, &vscode_snapshot);

            if !plan.writes_zed() && !plan.writes_vscode() {
                show_status_toast(&workspace, no_changes_message(&plan), cx);
                return;
            }

            if plan.writes_vscode()
                && is_store_running(&store)
                && !confirm_running_vscode_write(&store, cx).await
            {
                return;
            }

            let mut result = ApplyResult::default();
            match apply_zed_recent_plan(db.clone(), plan.add_zed_recent.clone()).await {
                Ok(count) => result.zed_recent_added = count,
                Err(err) => {
                    show_error("Failed to update Zed Open Recent", &err, cx).await;
                    return;
                }
            }

            if !plan.add_zed_remote.is_empty() {
                let changed = Arc::new(AtomicUsize::new(0));
                let entries = plan.add_zed_remote.clone();
                let changed_for_update = changed.clone();
                let update = cx.update(|_, cx| {
                    settings::update_settings_file_with_completion(
                        fs.clone(),
                        cx,
                        move |settings, _| {
                            let count = merge_remote_settings(&mut settings.remote, &entries);
                            changed_for_update.store(count, Ordering::Release);
                        },
                    )
                });

                match update {
                    Ok(receiver) => match receiver.await {
                        Ok(Ok(())) => {
                            result.zed_remote_added = changed.load(Ordering::Acquire);
                        }
                        Ok(Err(err)) => {
                            show_error("Failed to update Zed Open Remote", &err, cx).await;
                            return;
                        }
                        Err(_) => {
                            let err = anyhow!("settings update was canceled");
                            show_error("Failed to update Zed Open Remote", &err, cx).await;
                            return;
                        }
                    },
                    Err(err) => {
                        show_error("Failed to update Zed Open Remote", &err, cx).await;
                        return;
                    }
                }
            }

            if !plan.add_vscode_recent.is_empty() {
                match write_vscode_history(&store, &plan.add_vscode_recent) {
                    Ok(backups) => {
                        result.vscode_recent_added = plan.add_vscode_recent.len();
                        result.vscode_backups = backups;
                    }
                    Err(err) => {
                        show_error("Failed to update VS Code history", &err, cx).await;
                        return;
                    }
                }
            }

            show_status_toast(&workspace, result_message(mode, &result), cx);
        })
        .detach();
    });
}

async fn select_store(
    stores: Vec<VsCodeHistoryStore>,
    cx: &mut gpui::AsyncWindowContext,
) -> Option<VsCodeHistoryStore> {
    match stores.len() {
        0 => {
            let _ = cx
                .prompt(
                    PromptLevel::Warning,
                    "No VS Code history found",
                    Some("No supported VS Code, VS Code Insiders, or VSCodium state database was found."),
                    &["OK"],
                )
                .await;
            None
        }
        1 => stores.into_iter().next(),
        _ => {
            let detail = stores
                .iter()
                .enumerate()
                .map(|(index, store)| {
                    format!(
                        "{}. {} ({})",
                        index + 1,
                        store.app_name,
                        store.state_db_path.display()
                    )
                })
                .collect::<Vec<_>>()
                .join("\n");
            let answers = match stores.len() {
                2 => vec![stores[0].app_name, stores[1].app_name, "Cancel"],
                _ => vec![
                    stores[0].app_name,
                    stores[1].app_name,
                    stores[2].app_name,
                    "Cancel",
                ],
            };
            let selected = cx
                .prompt(
                    PromptLevel::Info,
                    "Choose VS Code history source",
                    Some(&detail),
                    &answers,
                )
                .await
                .ok()?;
            stores.into_iter().nth(selected)
        }
    }
}

async fn confirm_running_vscode_write(
    store: &VsCodeHistoryStore,
    cx: &mut gpui::AsyncWindowContext,
) -> bool {
    let detail = format!(
        "{} appears to be running. Zed will back up VS Code's state database and then attempt a normal SQLite write. If the database is locked, the sync will stop without replacing files.\n\n{}",
        store.app_name,
        store.state_db_path.display()
    );
    cx.prompt(
        PromptLevel::Warning,
        "VS Code is running",
        Some(&detail),
        &["Write Anyway", "Cancel"],
    )
    .await
    .ok()
        == Some(0)
}

fn no_changes_message(plan: &SyncPlan) -> String {
    let message = match plan.mode {
        VsCodeHistorySyncMode::Import => "Zed already includes VS Code history.",
        VsCodeHistorySyncMode::Export => "VS Code already includes Zed history.",
        VsCodeHistorySyncMode::Sync => "Zed and VS Code history are already in sync.",
    };
    if plan.unsupported.is_empty() {
        message.to_string()
    } else {
        let first_skipped = plan
            .unsupported
            .first()
            .map(|entry| format!(" First skipped: {} ({})", entry.label, entry.reason))
            .unwrap_or_default();
        format!(
            "{message} Skipped {} unsupported entries.{first_skipped}",
            plan.unsupported.len(),
        )
    }
}

fn result_message(mode: VsCodeHistorySyncMode, result: &ApplyResult) -> String {
    let backup_summary = if result.vscode_backups.is_empty() {
        String::new()
    } else {
        let first_backup = &result.vscode_backups[0];
        format!(
            ", {} backups ({} -> {})",
            result.vscode_backups.len(),
            first_backup.original.display(),
            first_backup.backup.display()
        )
    };
    match mode {
        VsCodeHistorySyncMode::Import => format!(
            "Imported VS Code history: +{} recent, +{} remote.",
            result.zed_recent_added, result.zed_remote_added
        ),
        VsCodeHistorySyncMode::Export => format!(
            "Exported Zed history to VS Code: +{} entries{}.",
            result.vscode_recent_added, backup_summary
        ),
        VsCodeHistorySyncMode::Sync => format!(
            "Synced Zed and VS Code history: +{} recent, +{} remote, +{} VS Code{}.",
            result.zed_recent_added,
            result.zed_remote_added,
            result.vscode_recent_added,
            backup_summary
        ),
    }
}

struct VsCodeHistorySyncToast;

fn show_status_toast(
    workspace: &gpui::WeakEntity<Workspace>,
    message: String,
    cx: &mut gpui::AsyncWindowContext,
) {
    workspace
        .update(cx, |workspace, cx| {
            workspace.show_toast(
                Toast::new(NotificationId::unique::<VsCodeHistorySyncToast>(), message).autohide(),
                cx,
            );
        })
        .ok();
}

async fn show_error(title: &str, error: &anyhow::Error, cx: &mut gpui::AsyncWindowContext) {
    let detail = error.to_string();
    let _ = cx
        .prompt(PromptLevel::Critical, title, Some(&detail), &["OK"])
        .await;
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ProjectHistoryEntry {
    Local {
        paths: Vec<PathBuf>,
    },
    Ssh {
        host: String,
        username: Option<String>,
        port: Option<u16>,
        paths: Vec<String>,
    },
    Wsl {
        distro_name: String,
        user: Option<String>,
        paths: Vec<String>,
    },
}

#[derive(Clone, Debug)]
pub struct UnsupportedHistoryEntry {
    pub label: String,
    pub reason: String,
}

#[derive(Clone, Debug, Default)]
pub struct HistorySnapshot {
    pub entries: Vec<ProjectHistoryEntry>,
    pub writable_recent_entries: Vec<ProjectHistoryEntry>,
    pub unsupported: Vec<UnsupportedHistoryEntry>,
}

#[derive(Clone, Debug, Default)]
pub struct ZedHistorySnapshot {
    pub recent_entries: Vec<ProjectHistoryEntry>,
    pub remote_entries: Vec<ProjectHistoryEntry>,
}

#[derive(Clone, Debug, Default)]
pub struct SyncPlan {
    pub mode: VsCodeHistorySyncMode,
    pub add_zed_recent: Vec<ProjectHistoryEntry>,
    pub add_zed_remote: Vec<ProjectHistoryEntry>,
    pub add_vscode_recent: Vec<ProjectHistoryEntry>,
    pub unsupported: Vec<UnsupportedHistoryEntry>,
}

#[derive(Clone, Debug)]
pub struct VsCodeHistoryStore {
    pub app_name: &'static str,
    pub state_db_path: PathBuf,
    pub process_names: &'static [&'static str],
}

#[derive(Clone, Debug)]
pub struct VsCodeWriteBackup {
    pub original: PathBuf,
    pub backup: PathBuf,
}

#[derive(Clone, Debug, Default)]
pub struct ApplyResult {
    pub zed_recent_added: usize,
    pub zed_remote_added: usize,
    pub vscode_recent_added: usize,
    pub vscode_backups: Vec<VsCodeWriteBackup>,
}

#[derive(Debug, Deserialize, Serialize, Default, Clone)]
struct VsCodeRecentlyOpened {
    #[serde(default)]
    entries: Vec<VsCodeRecentEntry>,
    #[serde(flatten)]
    extra: Map<String, Value>,
}

#[derive(Debug, Deserialize, Serialize, Clone, Default)]
#[serde(rename_all = "camelCase")]
struct VsCodeRecentEntry {
    #[serde(skip_serializing_if = "Option::is_none")]
    folder_uri: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    file_uri: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    workspace: Option<VsCodeWorkspaceEntry>,
    #[serde(skip_serializing_if = "Option::is_none")]
    label: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    remote_authority: Option<String>,
    #[serde(flatten)]
    extra: Map<String, Value>,
}

#[derive(Debug, Deserialize, Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct VsCodeWorkspaceEntry {
    id: Option<String>,
    config_path: String,
    #[serde(flatten)]
    extra: Map<String, Value>,
}

#[derive(Debug, Deserialize)]
struct VsCodeWorkspaceStorageEntry {
    folder: Option<String>,
    workspace: Option<String>,
}

impl SyncPlan {
    pub fn writes_vscode(&self) -> bool {
        !self.add_vscode_recent.is_empty()
    }

    pub fn writes_zed(&self) -> bool {
        !self.add_zed_recent.is_empty() || !self.add_zed_remote.is_empty()
    }
}

impl ProjectHistoryEntry {
    fn key(&self) -> HistoryEntryKey {
        match self {
            ProjectHistoryEntry::Local { paths } => HistoryEntryKey::Local(paths.clone()),
            ProjectHistoryEntry::Ssh {
                host,
                username,
                port,
                paths,
            } => HistoryEntryKey::Ssh {
                host: host.clone(),
                username: username.clone(),
                port: *port,
                paths: paths.clone(),
            },
            ProjectHistoryEntry::Wsl {
                distro_name,
                user,
                paths,
            } => HistoryEntryKey::Wsl {
                distro_name: distro_name.clone(),
                user: user.clone(),
                paths: paths.clone(),
            },
        }
    }

    fn to_recent_import(&self, timestamp: DateTime<Utc>) -> RecentWorkspaceImport {
        match self {
            ProjectHistoryEntry::Local { paths } => RecentWorkspaceImport {
                location: SerializedWorkspaceLocation::Local,
                paths: PathList::new(paths),
                identity_paths: None,
                timestamp: Some(timestamp),
            },
            ProjectHistoryEntry::Ssh {
                host,
                username,
                port,
                paths,
            } => {
                let path_bufs = paths.iter().map(PathBuf::from).collect::<Vec<_>>();
                RecentWorkspaceImport {
                    location: SerializedWorkspaceLocation::Remote(RemoteConnectionOptions::Ssh(
                        SshConnectionOptions {
                            host: host.clone().into(),
                            username: username.clone(),
                            port: *port,
                            ..Default::default()
                        },
                    )),
                    paths: PathList::new(&path_bufs),
                    identity_paths: None,
                    timestamp: Some(timestamp),
                }
            }
            ProjectHistoryEntry::Wsl {
                distro_name,
                user,
                paths,
            } => {
                let path_bufs = paths.iter().map(PathBuf::from).collect::<Vec<_>>();
                RecentWorkspaceImport {
                    location: SerializedWorkspaceLocation::Remote(RemoteConnectionOptions::Wsl(
                        WslConnectionOptions {
                            distro_name: distro_name.clone(),
                            user: user.clone(),
                        },
                    )),
                    paths: PathList::new(&path_bufs),
                    identity_paths: None,
                    timestamp: Some(timestamp),
                }
            }
        }
    }

    fn to_vscode_recent_entry(&self) -> Option<VsCodeRecentEntry> {
        match self {
            ProjectHistoryEntry::Local { paths } => paths.first().and_then(|path| {
                Url::from_directory_path(path)
                    .ok()
                    .map(|url| VsCodeRecentEntry {
                        folder_uri: Some(url.to_string()),
                        ..Default::default()
                    })
            }),
            ProjectHistoryEntry::Ssh {
                host,
                username,
                port,
                paths,
            } => {
                let path = paths.first()?;
                let authority = ssh_remote_authority(host, username.as_deref(), *port);
                Some(VsCodeRecentEntry {
                    folder_uri: Some(format!(
                        "vscode-remote://{}/{}",
                        authority,
                        encode_remote_path(path).trim_start_matches('/')
                    )),
                    remote_authority: Some(authority),
                    ..Default::default()
                })
            }
            ProjectHistoryEntry::Wsl {
                distro_name, paths, ..
            } => {
                let path = paths.first()?;
                let authority = format!("wsl+{}", encode_authority(distro_name));
                Some(VsCodeRecentEntry {
                    folder_uri: Some(format!(
                        "vscode-remote://{}/{}",
                        authority,
                        encode_remote_path(path).trim_start_matches('/')
                    )),
                    remote_authority: Some(authority),
                    ..Default::default()
                })
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum HistoryEntryKey {
    Local(Vec<PathBuf>),
    Ssh {
        host: String,
        username: Option<String>,
        port: Option<u16>,
        paths: Vec<String>,
    },
    Wsl {
        distro_name: String,
        user: Option<String>,
        paths: Vec<String>,
    },
}

pub fn discover_vscode_history_stores() -> Vec<VsCodeHistoryStore> {
    vscode_base_dirs()
        .into_iter()
        .flat_map(|base| {
            [
                ("VS Code", "Code", VSCODE_PROCESS_NAMES),
                (
                    "VS Code Insiders",
                    "Code - Insiders",
                    VSCODE_INSIDERS_PROCESS_NAMES,
                ),
                ("VSCodium", "VSCodium", VSCODIUM_PROCESS_NAMES),
            ]
            .into_iter()
            .filter_map(move |(app_name, dir_name, process_names)| {
                let state_db_path = base
                    .join(dir_name)
                    .join("User")
                    .join("globalStorage")
                    .join("state.vscdb");
                state_db_path.exists().then_some(VsCodeHistoryStore {
                    app_name,
                    state_db_path,
                    process_names,
                })
            })
        })
        .collect()
}

#[cfg(target_os = "macos")]
fn vscode_base_dirs() -> Vec<PathBuf> {
    dirs::home_dir()
        .map(|home| vec![home.join("Library").join("Application Support")])
        .unwrap_or_default()
}

#[cfg(target_os = "windows")]
fn vscode_base_dirs() -> Vec<PathBuf> {
    dirs::config_dir().into_iter().collect()
}

#[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
fn vscode_base_dirs() -> Vec<PathBuf> {
    dirs::config_dir().into_iter().collect()
}

pub fn is_store_running(store: &VsCodeHistoryStore) -> bool {
    store.process_names.iter().any(|name| process_running(name))
}

#[cfg(target_os = "windows")]
fn process_running(name: &str) -> bool {
    Command::new("tasklist")
        .output()
        .ok()
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .map(|output| output.lines().any(|line| line.contains(name)))
        .unwrap_or(false)
}

#[cfg(not(target_os = "windows"))]
fn process_running(name: &str) -> bool {
    Command::new("pgrep")
        .arg("-x")
        .arg(name)
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

pub fn read_vscode_history(store: &VsCodeHistoryStore) -> Result<HistorySnapshot> {
    let history = read_vscode_recently_opened(&store.state_db_path)?;
    let recent_snapshot = vscode_history_to_snapshot(history);
    let mut snapshot = HistorySnapshot {
        writable_recent_entries: recent_snapshot.entries.clone(),
        ..recent_snapshot
    };
    let workspace_storage_snapshot = read_vscode_workspace_storage_history(store)?;
    merge_history_snapshot(&mut snapshot, workspace_storage_snapshot);
    let global_storage_snapshot = read_vscode_global_storage_history(store)?;
    merge_history_snapshot(&mut snapshot, global_storage_snapshot);
    Ok(snapshot)
}

fn read_vscode_recently_opened(path: &Path) -> Result<VsCodeRecentlyOpened> {
    let connection = open_existing_vscode_db(path)?;
    let raw: Vec<Vec<u8>> =
        connection.select_bound("SELECT value FROM ItemTable WHERE key = ?1")?(VSCODE_HISTORY_KEY)?;
    let Some(raw) = raw.into_iter().next() else {
        return Ok(VsCodeRecentlyOpened::default());
    };
    serde_json::from_slice(&raw).context("parse VS Code recently opened history")
}

fn read_vscode_global_storage_history(store: &VsCodeHistoryStore) -> Result<HistorySnapshot> {
    let Some(global_storage_dir) = store.state_db_path.parent() else {
        return Ok(HistorySnapshot::default());
    };
    let storage_json_path = global_storage_dir.join("storage.json");
    if !storage_json_path.is_file() {
        return Ok(HistorySnapshot::default());
    }

    let raw = fs::read_to_string(&storage_json_path)
        .with_context(|| format!("read {}", storage_json_path.display()))?;
    let value: Value = serde_json::from_str(&raw)
        .with_context(|| format!("parse {}", storage_json_path.display()))?;

    let mut snapshot = HistorySnapshot::default();
    let mut seen = HashSet::new();

    if let Some(workspaces) = value
        .pointer("/profileAssociations/workspaces")
        .and_then(Value::as_object)
    {
        for uri in workspaces.keys() {
            push_vscode_folder_uri(&mut snapshot, &mut seen, uri);
        }
    }

    if let Some(folders) = value
        .pointer("/backupWorkspaces/folders")
        .and_then(Value::as_array)
    {
        for folder in folders {
            if let Some(uri) = folder.get("folderUri").and_then(Value::as_str) {
                push_vscode_folder_uri(&mut snapshot, &mut seen, uri);
            }
        }
    }

    Ok(snapshot)
}

fn read_vscode_workspace_storage_history(store: &VsCodeHistoryStore) -> Result<HistorySnapshot> {
    let Some(user_dir) = store.state_db_path.parent().and_then(Path::parent) else {
        return Ok(HistorySnapshot::default());
    };
    let workspace_storage_dir = user_dir.join("workspaceStorage");
    if !workspace_storage_dir.is_dir() {
        return Ok(HistorySnapshot::default());
    }

    let mut workspace_files = Vec::new();
    for entry in fs::read_dir(&workspace_storage_dir)
        .with_context(|| format!("read {}", workspace_storage_dir.display()))?
    {
        let entry = entry?;
        let workspace_file = entry.path().join("workspace.json");
        if workspace_file.is_file() {
            let modified = workspace_file
                .metadata()
                .and_then(|metadata| metadata.modified())
                .ok();
            workspace_files.push((modified, workspace_file));
        }
    }
    workspace_files.sort_by(|(left_modified, left_path), (right_modified, right_path)| {
        right_modified
            .cmp(left_modified)
            .then_with(|| left_path.cmp(right_path))
    });

    let mut snapshot = HistorySnapshot::default();
    let mut seen = HashSet::new();
    for (_, workspace_file) in workspace_files {
        match read_vscode_workspace_storage_entry(&workspace_file) {
            Ok(Some(entry)) => push_unique(&mut snapshot.entries, &mut seen, entry),
            Ok(None) => {}
            Err(reason) => snapshot.unsupported.push(UnsupportedHistoryEntry {
                label: workspace_file.display().to_string(),
                reason,
            }),
        }
    }

    Ok(snapshot)
}

fn push_vscode_folder_uri(
    snapshot: &mut HistorySnapshot,
    seen: &mut HashSet<HistoryEntryKey>,
    uri: &str,
) {
    match parse_vscode_folder_uri(uri) {
        Ok(Some(entry)) => push_unique(&mut snapshot.entries, seen, entry),
        Ok(None) => {}
        Err(reason) => snapshot.unsupported.push(UnsupportedHistoryEntry {
            label: uri.to_owned(),
            reason,
        }),
    }
}

fn read_vscode_workspace_storage_entry(
    workspace_file: &Path,
) -> std::result::Result<Option<ProjectHistoryEntry>, String> {
    let raw = fs::read_to_string(workspace_file).map_err(|err| err.to_string())?;
    let entry: VsCodeWorkspaceStorageEntry = serde_json::from_str(&raw)
        .map_err(|err| format!("Invalid workspace storage JSON: {err}"))?;

    if let Some(folder_uri) = entry.folder {
        return parse_vscode_folder_uri(&folder_uri);
    }

    if entry.workspace.is_some() {
        return Err("VS Code workspace files are not supported yet".to_owned());
    }

    Ok(None)
}

pub fn write_vscode_history(
    store: &VsCodeHistoryStore,
    entries_to_add: &[ProjectHistoryEntry],
) -> Result<Vec<VsCodeWriteBackup>> {
    let mut history = read_vscode_recently_opened(&store.state_db_path)?;
    let mut existing_keys = vscode_history_to_snapshot(history.clone())
        .entries
        .into_iter()
        .map(|entry| entry.key())
        .collect::<HashSet<_>>();

    let mut encoded = Vec::new();
    for entry in entries_to_add {
        if existing_keys.insert(entry.key())
            && let Some(encoded_entry) = entry.to_vscode_recent_entry()
        {
            encoded.push(encoded_entry);
        }
    }

    if encoded.is_empty() {
        return Ok(Vec::new());
    }

    let backups = backup_vscode_db_files(&store.state_db_path)?;
    history.entries.splice(0..0, encoded);
    let serialized = serde_json::to_vec(&history).context("serialize VS Code history")?;

    let connection = open_existing_vscode_db(&store.state_db_path)?;
    connection.exec_bound::<(&str, Vec<u8>)>(
        "INSERT INTO ItemTable(key, value) VALUES (?1, ?2) \
             ON CONFLICT(key) DO UPDATE SET value = ?2",
    )?((VSCODE_HISTORY_KEY, serialized))
    .map_err(|err| {
        if is_sqlite_busy_error(&err) {
            anyhow!("VS Code history database is locked or busy: {err:#}")
        } else {
            err
        }
    })?;

    Ok(backups)
}

fn open_existing_vscode_db(path: &Path) -> Result<Connection> {
    if !path.exists() {
        anyhow::bail!("VS Code state database does not exist: {}", path.display());
    }

    let connection = Connection::open_file(path.to_string_lossy().as_ref());
    if !connection.persistent() {
        anyhow::bail!("failed to open VS Code state database: {}", path.display());
    }
    Ok(connection)
}

fn backup_vscode_db_files(path: &Path) -> Result<Vec<VsCodeWriteBackup>> {
    let timestamp = Utc::now().format("%Y%m%d-%H%M%S").to_string();
    let candidates = [
        path.to_path_buf(),
        PathBuf::from(format!("{}-wal", path.display())),
        PathBuf::from(format!("{}-shm", path.display())),
    ];
    let mut backups = Vec::new();
    for original in candidates {
        if original.exists() {
            let backup = original.with_extension(format!(
                "{}.backup-{}",
                original
                    .extension()
                    .and_then(|extension| extension.to_str())
                    .unwrap_or("vscdb"),
                timestamp
            ));
            fs::copy(&original, &backup)
                .with_context(|| format!("backup {}", original.display()))?;
            backups.push(VsCodeWriteBackup { original, backup });
        }
    }
    Ok(backups)
}

fn is_sqlite_busy_error(err: &anyhow::Error) -> bool {
    let text = err.to_string().to_lowercase();
    text.contains("database is locked")
        || text.contains("database is busy")
        || text.contains("code 5")
        || text.contains("code 6")
}

pub fn zed_snapshot(
    recent_workspaces: &[RecentWorkspace],
    ssh_connections: impl IntoIterator<Item = SshConnection>,
    wsl_connections: impl IntoIterator<Item = WslConnection>,
) -> ZedHistorySnapshot {
    let mut recent_entries = Vec::new();
    let mut recent_seen = HashSet::new();
    let mut remote_entries = Vec::new();
    let mut remote_seen = HashSet::new();

    for workspace in recent_workspaces {
        if let Some(entry) = entry_from_recent_workspace(workspace) {
            push_unique(&mut recent_entries, &mut recent_seen, entry);
        }
    }

    for connection in ssh_connections {
        for project in &connection.projects {
            if !project.paths.is_empty() {
                push_unique(
                    &mut remote_entries,
                    &mut remote_seen,
                    ProjectHistoryEntry::Ssh {
                        host: connection.host.clone(),
                        username: connection.username.clone(),
                        port: connection.port,
                        paths: project.paths.clone(),
                    },
                );
            }
        }
    }

    for connection in wsl_connections {
        for project in &connection.projects {
            if !project.paths.is_empty() {
                push_unique(
                    &mut remote_entries,
                    &mut remote_seen,
                    ProjectHistoryEntry::Wsl {
                        distro_name: connection.distro_name.clone(),
                        user: connection.user.clone(),
                        paths: project.paths.clone(),
                    },
                );
            }
        }
    }

    ZedHistorySnapshot {
        recent_entries,
        remote_entries,
    }
}

fn entry_from_recent_workspace(workspace: &RecentWorkspace) -> Option<ProjectHistoryEntry> {
    match &workspace.location {
        SerializedWorkspaceLocation::Local => Some(ProjectHistoryEntry::Local {
            paths: workspace.paths.paths().to_vec(),
        }),
        SerializedWorkspaceLocation::Remote(RemoteConnectionOptions::Ssh(options)) => {
            Some(ProjectHistoryEntry::Ssh {
                host: options.host.to_string(),
                username: options.username.clone(),
                port: options.port,
                paths: workspace
                    .paths
                    .paths()
                    .iter()
                    .map(|path| path.to_string_lossy().into_owned())
                    .collect(),
            })
        }
        SerializedWorkspaceLocation::Remote(RemoteConnectionOptions::Wsl(options)) => {
            Some(ProjectHistoryEntry::Wsl {
                distro_name: options.distro_name.clone(),
                user: options.user.clone(),
                paths: workspace
                    .paths
                    .paths()
                    .iter()
                    .map(|path| path.to_string_lossy().into_owned())
                    .collect(),
            })
        }
        SerializedWorkspaceLocation::Remote(RemoteConnectionOptions::Docker(_)) => None,
        #[cfg(any(test, feature = "test-support"))]
        SerializedWorkspaceLocation::Remote(RemoteConnectionOptions::Mock(_)) => None,
    }
}

pub fn build_sync_plan(
    mode: VsCodeHistorySyncMode,
    zed: &ZedHistorySnapshot,
    vscode: &HistorySnapshot,
) -> SyncPlan {
    let zed_recent_keys = zed
        .recent_entries
        .iter()
        .map(ProjectHistoryEntry::key)
        .collect::<HashSet<_>>();
    let zed_remote_keys = zed
        .remote_entries
        .iter()
        .map(ProjectHistoryEntry::key)
        .collect::<HashSet<_>>();
    let vscode_writable_recent_keys = vscode
        .writable_recent_entries
        .iter()
        .map(ProjectHistoryEntry::key)
        .collect::<HashSet<_>>();

    let mut add_zed_recent = Vec::new();
    let mut add_zed_remote = Vec::new();
    let mut add_vscode_recent = Vec::new();

    if matches!(
        mode,
        VsCodeHistorySyncMode::Import | VsCodeHistorySyncMode::Sync
    ) {
        for entry in &vscode.entries {
            if !zed_recent_keys.contains(&entry.key()) {
                add_zed_recent.push(entry.clone());
            }
            if is_remote_entry(entry) && !zed_remote_keys.contains(&entry.key()) {
                add_zed_remote.push(entry.clone());
            }
        }
    }

    if matches!(
        mode,
        VsCodeHistorySyncMode::Export | VsCodeHistorySyncMode::Sync
    ) {
        for entry in zed_all_entries(zed) {
            if !vscode_writable_recent_keys.contains(&entry.key()) {
                add_vscode_recent.push(entry);
            }
        }

        if matches!(mode, VsCodeHistorySyncMode::Sync) {
            for entry in zed
                .recent_entries
                .iter()
                .filter(|entry| is_remote_entry(entry))
            {
                if !zed_remote_keys.contains(&entry.key()) {
                    add_zed_remote.push(entry.clone());
                }
            }
        }
    }

    dedupe_entries(&mut add_zed_recent);
    dedupe_entries(&mut add_zed_remote);
    dedupe_entries(&mut add_vscode_recent);

    SyncPlan {
        mode,
        add_zed_recent,
        add_zed_remote,
        add_vscode_recent,
        unsupported: vscode.unsupported.clone(),
    }
}

fn zed_all_entries(zed: &ZedHistorySnapshot) -> Vec<ProjectHistoryEntry> {
    let mut entries = Vec::new();
    let mut seen = HashSet::new();
    for entry in zed
        .recent_entries
        .iter()
        .chain(zed.remote_entries.iter())
        .cloned()
    {
        push_unique(&mut entries, &mut seen, entry);
    }
    entries
}

pub async fn apply_zed_recent_plan(
    db: WorkspaceDb,
    entries: Vec<ProjectHistoryEntry>,
) -> Result<usize> {
    if entries.is_empty() {
        return Ok(0);
    }

    let now = Utc::now();
    let imports = entries
        .into_iter()
        .enumerate()
        .map(|(index, entry)| entry.to_recent_import(now - Duration::seconds(index as i64 + 1)))
        .collect::<Vec<_>>();
    let count = imports.len();
    db.import_recent_workspaces(imports).await?;
    Ok(count)
}

pub fn merge_remote_settings(
    settings: &mut RemoteSettingsContent,
    entries: &[ProjectHistoryEntry],
) -> usize {
    let mut added = 0;
    for entry in entries {
        match entry {
            ProjectHistoryEntry::Ssh {
                host,
                username,
                port,
                paths,
            } => {
                if paths.is_empty() {
                    continue;
                }
                let connections = settings.ssh_connections.get_or_insert_with(Vec::new);
                let connection = match connections.iter_mut().find(|connection| {
                    connection.host == *host
                        && connection.username == *username
                        && connection.port == *port
                }) {
                    Some(connection) => connection,
                    None => {
                        connections.push(SshConnection {
                            host: host.clone(),
                            username: username.clone(),
                            port: *port,
                            projects: BTreeSet::new(),
                            ..Default::default()
                        });
                        connections.last_mut().unwrap()
                    }
                };
                if connection.projects.insert(RemoteProject {
                    paths: paths.clone(),
                }) {
                    added += 1;
                }
            }
            ProjectHistoryEntry::Wsl {
                distro_name,
                user,
                paths,
            } => {
                if paths.is_empty() {
                    continue;
                }
                let connections = settings.wsl_connections.get_or_insert_with(Vec::new);
                let connection = match connections.iter_mut().find(|connection| {
                    connection.distro_name == *distro_name && connection.user == *user
                }) {
                    Some(connection) => connection,
                    None => {
                        connections.push(WslConnection {
                            distro_name: distro_name.clone(),
                            user: user.clone(),
                            projects: BTreeSet::new(),
                        });
                        connections.last_mut().unwrap()
                    }
                };
                if connection.projects.insert(RemoteProject {
                    paths: paths.clone(),
                }) {
                    added += 1;
                }
            }
            ProjectHistoryEntry::Local { .. } => {}
        }
    }
    added
}

fn vscode_history_to_snapshot(history: VsCodeRecentlyOpened) -> HistorySnapshot {
    let mut snapshot = HistorySnapshot::default();
    let mut seen = HashSet::new();

    for entry in history.entries {
        match parse_vscode_recent_entry(&entry) {
            Ok(Some(entry)) => push_unique(&mut snapshot.entries, &mut seen, entry),
            Ok(None) => {}
            Err(reason) => snapshot.unsupported.push(UnsupportedHistoryEntry {
                label: entry
                    .label
                    .or(entry.folder_uri)
                    .or(entry.file_uri)
                    .or_else(|| entry.workspace.map(|workspace| workspace.config_path))
                    .unwrap_or_else(|| "Unknown VS Code history entry".to_owned()),
                reason,
            }),
        }
    }

    snapshot
}

fn merge_history_snapshot(target: &mut HistorySnapshot, source: HistorySnapshot) {
    let mut seen = target
        .entries
        .iter()
        .map(ProjectHistoryEntry::key)
        .collect::<HashSet<_>>();
    for entry in source.entries {
        push_unique(&mut target.entries, &mut seen, entry);
    }
    target.unsupported.extend(source.unsupported);
}

fn parse_vscode_recent_entry(
    entry: &VsCodeRecentEntry,
) -> std::result::Result<Option<ProjectHistoryEntry>, String> {
    let Some(uri) = entry.folder_uri.as_deref() else {
        if entry.workspace.is_some() {
            return Err("VS Code workspace files are not supported yet".to_owned());
        }
        if entry.file_uri.is_some() {
            return Err("VS Code file entries are not project folders".to_owned());
        }
        return Ok(None);
    };

    if let Some(authority) = entry.remote_authority.as_deref() {
        return parse_remote_vscode_uri(authority, uri).map(Some);
    }

    parse_vscode_folder_uri(uri)
}

fn parse_vscode_folder_uri(uri: &str) -> std::result::Result<Option<ProjectHistoryEntry>, String> {
    let url = Url::parse(uri).map_err(|err| format!("Invalid URI: {err}"))?;
    match url.scheme() {
        "file" | "path" => {
            let path = if url.scheme() == "file" {
                url.to_file_path()
                    .map_err(|_| "Invalid file URI path".to_owned())?
            } else {
                PathBuf::from(
                    percent_decode_str(url.path())
                        .decode_utf8_lossy()
                        .into_owned(),
                )
            };
            Ok(Some(ProjectHistoryEntry::Local { paths: vec![path] }))
        }
        "vscode-remote" => {
            let authority = url
                .host_str()
                .ok_or_else(|| "Missing remote authority".to_owned())?;
            parse_remote_vscode_uri(authority, uri).map(Some)
        }
        other => Err(format!("Unsupported URI scheme: {other}")),
    }
}

fn parse_remote_vscode_uri(
    authority: &str,
    uri: &str,
) -> std::result::Result<ProjectHistoryEntry, String> {
    let url = Url::parse(uri).map_err(|err| format!("Invalid remote URI: {err}"))?;
    let path = decode_remote_path(url.path());
    let authority = decode_authority(authority);

    if let Some(ssh_target) = authority.strip_prefix("ssh-remote+") {
        let options =
            SshConnectionOptions::parse_command_line(&decode_vscode_ssh_target(ssh_target))
                .map_err(|err| format!("Unsupported SSH authority: {err:#}"))?;
        return Ok(ProjectHistoryEntry::Ssh {
            host: options.host.to_string(),
            username: options.username,
            port: options.port,
            paths: vec![path],
        });
    }

    if let Some(distro_name) = authority.strip_prefix("wsl+") {
        return Ok(ProjectHistoryEntry::Wsl {
            distro_name: distro_name.to_owned(),
            user: None,
            paths: vec![path],
        });
    }

    Err(format!("Unsupported remote authority: {authority}"))
}

fn push_unique(
    entries: &mut Vec<ProjectHistoryEntry>,
    seen: &mut HashSet<HistoryEntryKey>,
    entry: ProjectHistoryEntry,
) {
    if seen.insert(entry.key()) {
        entries.push(entry);
    }
}

fn dedupe_entries(entries: &mut Vec<ProjectHistoryEntry>) {
    let mut seen = HashSet::new();
    entries.retain(|entry| seen.insert(entry.key()));
}

fn is_remote_entry(entry: &ProjectHistoryEntry) -> bool {
    matches!(
        entry,
        ProjectHistoryEntry::Ssh { .. } | ProjectHistoryEntry::Wsl { .. }
    )
}

fn ssh_remote_authority(host: &str, username: Option<&str>, port: Option<u16>) -> String {
    let mut target = String::new();
    if let Some(username) = username
        && !username.is_empty()
    {
        target.push_str(username);
        target.push('@');
    }
    target.push_str(host);
    if let Some(port) = port {
        target.push(':');
        target.push_str(&port.to_string());
    }
    format!("ssh-remote+{}", encode_authority(&target))
}

fn encode_authority(authority: &str) -> String {
    utf8_percent_encode(authority, URI_PATH_ENCODE_SET).to_string()
}

fn decode_authority(authority: &str) -> String {
    percent_decode_str(authority)
        .decode_utf8_lossy()
        .into_owned()
}

fn decode_vscode_ssh_target(target: &str) -> String {
    let target = decode_authority(target);
    if let Some(host_name) = vscode_ssh_host_name_from_json(&target) {
        return host_name;
    }
    if let Some(decoded_hex) = decode_hex_string(&target)
        && let Some(host_name) = vscode_ssh_host_name_from_json(&decoded_hex)
    {
        return host_name;
    }
    target
}

fn vscode_ssh_host_name_from_json(text: &str) -> Option<String> {
    let value: Value = serde_json::from_str(text).ok()?;
    ["hostName", "configuredName", "hostname"]
        .into_iter()
        .find_map(|key| value.get(key)?.as_str().map(ToOwned::to_owned))
}

fn decode_hex_string(text: &str) -> Option<String> {
    if text.len() % 2 != 0 || !text.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }

    let bytes = text
        .as_bytes()
        .chunks_exact(2)
        .map(|chunk| {
            let hex = std::str::from_utf8(chunk).ok()?;
            u8::from_str_radix(hex, 16).ok()
        })
        .collect::<Option<Vec<_>>>()?;

    String::from_utf8(bytes).ok()
}

fn encode_remote_path(path: &str) -> String {
    utf8_percent_encode(path, URI_PATH_ENCODE_SET).to_string()
}

fn decode_remote_path(path: &str) -> String {
    let decoded = percent_decode_str(path).decode_utf8_lossy().into_owned();
    if decoded.is_empty() {
        "/".to_owned()
    } else {
        decoded
    }
}

#[cfg(test)]
mod tests {
    use std::{
        io::Write,
        time::{Duration as StdDuration, SystemTime},
    };

    use db::sqlez::connection::Connection;
    use serde_json::json;
    use settings::RemoteSettingsContent;

    use super::*;

    fn sqlite_state_with_history(history: &VsCodeRecentlyOpened) -> tempfile::NamedTempFile {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(b"").unwrap();
        let connection = Connection::open_file(file.path().to_string_lossy().as_ref());
        connection
            .exec("CREATE TABLE ItemTable (key TEXT UNIQUE ON CONFLICT REPLACE, value BLOB);")
            .unwrap()()
        .unwrap();
        connection
            .exec_bound("INSERT INTO ItemTable(key, value) VALUES (?1, ?2)")
            .unwrap()((VSCODE_HISTORY_KEY, serde_json::to_vec(history).unwrap()))
        .unwrap();
        file
    }

    fn empty_sqlite_state(path: &Path) {
        let connection = Connection::open_file(path.to_string_lossy().as_ref());
        connection
            .exec("CREATE TABLE ItemTable (key TEXT UNIQUE ON CONFLICT REPLACE, value BLOB);")
            .unwrap()()
        .unwrap();
    }

    fn set_modified_time(path: &Path, seconds_since_epoch: u64) {
        let file = fs::OpenOptions::new().write(true).open(path).unwrap();
        file.set_times(
            fs::FileTimes::new()
                .set_modified(SystemTime::UNIX_EPOCH + StdDuration::from_secs(seconds_since_epoch)),
        )
        .unwrap();
    }

    #[test]
    fn parses_local_and_ssh_vscode_history() {
        let history = VsCodeRecentlyOpened {
            entries: vec![
                VsCodeRecentEntry {
                    folder_uri: Some("file:///Users/example/project".to_owned()),
                    ..Default::default()
                },
                VsCodeRecentEntry {
                    folder_uri: Some(
                        "vscode-remote://ssh-remote+me@example.com:2222/home/me/project".to_owned(),
                    ),
                    remote_authority: Some("ssh-remote+me@example.com:2222".to_owned()),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };

        let snapshot = vscode_history_to_snapshot(history);
        assert_eq!(
            snapshot.entries,
            vec![
                ProjectHistoryEntry::Local {
                    paths: vec![PathBuf::from("/Users/example/project")]
                },
                ProjectHistoryEntry::Ssh {
                    host: "example.com".to_owned(),
                    username: Some("me".to_owned()),
                    port: Some(2222),
                    paths: vec!["/home/me/project".to_owned()],
                }
            ]
        );
    }

    #[test]
    fn encodes_wsl_remote_uri_for_vscode_history() {
        let entry = ProjectHistoryEntry::Wsl {
            distro_name: "Ubuntu 22.04".to_owned(),
            user: None,
            paths: vec!["/repo/a#b?c%".to_owned()],
        };
        let vscode_entry = entry.to_vscode_recent_entry().unwrap();

        assert_eq!(
            vscode_entry.remote_authority.as_deref(),
            Some("wsl+Ubuntu%2022.04")
        );
        assert_eq!(
            vscode_entry.folder_uri.as_deref(),
            Some("vscode-remote://wsl+Ubuntu%2022.04/repo/a%23b%3Fc%25")
        );
        assert_eq!(
            vscode_history_to_snapshot(VsCodeRecentlyOpened {
                entries: vec![vscode_entry],
                ..Default::default()
            })
            .entries,
            vec![entry]
        );
    }

    #[test]
    fn skips_vscode_files_and_workspace_configs() {
        let snapshot = vscode_history_to_snapshot(VsCodeRecentlyOpened {
            entries: vec![
                VsCodeRecentEntry {
                    file_uri: Some("file:///tmp/readme.md".to_owned()),
                    ..Default::default()
                },
                VsCodeRecentEntry {
                    workspace: Some(VsCodeWorkspaceEntry {
                        id: Some("workspace-id".to_owned()),
                        config_path: "file:///tmp/project.code-workspace".to_owned(),
                        extra: Map::new(),
                    }),
                    ..Default::default()
                },
            ],
            ..Default::default()
        });

        assert!(snapshot.entries.is_empty());
        assert_eq!(snapshot.unsupported.len(), 2);
    }

    #[test]
    fn import_plan_adds_ssh_to_recent_and_remote() {
        let vscode = HistorySnapshot {
            entries: vec![ProjectHistoryEntry::Ssh {
                host: "example.com".to_owned(),
                username: None,
                port: None,
                paths: vec!["/repo".to_owned()],
            }],
            ..Default::default()
        };

        let plan = build_sync_plan(
            VsCodeHistorySyncMode::Import,
            &ZedHistorySnapshot::default(),
            &vscode,
        );

        assert_eq!(plan.add_zed_recent.len(), 1);
        assert_eq!(plan.add_zed_remote.len(), 1);
        assert_eq!(plan.add_vscode_recent.len(), 0);
    }

    #[test]
    fn sync_plan_exports_zed_remote_project() {
        let zed = ZedHistorySnapshot {
            recent_entries: vec![ProjectHistoryEntry::Ssh {
                host: "example.com".to_owned(),
                username: None,
                port: None,
                paths: vec!["/repo".to_owned()],
            }],
            remote_entries: Vec::new(),
        };

        let plan = build_sync_plan(
            VsCodeHistorySyncMode::Sync,
            &zed,
            &HistorySnapshot::default(),
        );

        assert_eq!(plan.add_vscode_recent.len(), 1);
        assert_eq!(plan.add_zed_remote.len(), 1);
    }

    #[test]
    fn import_plan_keeps_zed_recent_and_remote_distinct() {
        let entry = ProjectHistoryEntry::Ssh {
            host: "example.com".to_owned(),
            username: None,
            port: None,
            paths: vec!["/repo".to_owned()],
        };
        let zed = ZedHistorySnapshot {
            recent_entries: Vec::new(),
            remote_entries: vec![entry.clone()],
        };
        let vscode = HistorySnapshot {
            entries: vec![entry],
            ..Default::default()
        };

        let plan = build_sync_plan(VsCodeHistorySyncMode::Import, &zed, &vscode);

        assert_eq!(plan.add_zed_recent.len(), 1);
        assert_eq!(plan.add_zed_remote.len(), 0);
    }

    #[gpui::test]
    async fn imports_read_vscode_history_into_zed_recent_workspaces(cx: &mut gpui::TestAppContext) {
        let fs = ::fs::FakeFs::new(cx.executor());
        fs.insert_tree("/Users/example/project", json!({})).await;

        let file = sqlite_state_with_history(&VsCodeRecentlyOpened {
            entries: vec![
                VsCodeRecentEntry {
                    folder_uri: Some("file:///Users/example/project".to_owned()),
                    ..Default::default()
                },
                VsCodeRecentEntry {
                    folder_uri: Some(
                        "vscode-remote://ssh-remote+me@example.com:2222/home/me/project".to_owned(),
                    ),
                    remote_authority: Some("ssh-remote+me@example.com:2222".to_owned()),
                    ..Default::default()
                },
            ],
            ..Default::default()
        });
        let store = VsCodeHistoryStore {
            app_name: "fixture",
            state_db_path: file.path().to_path_buf(),
            process_names: &[],
        };

        let vscode_snapshot = read_vscode_history(&store).unwrap();
        let plan = build_sync_plan(
            VsCodeHistorySyncMode::Import,
            &ZedHistorySnapshot::default(),
            &vscode_snapshot,
        );

        assert_eq!(plan.add_zed_recent.len(), 2);
        assert_eq!(plan.add_zed_remote.len(), 1);
        assert_eq!(plan.add_vscode_recent.len(), 0);

        let db =
            WorkspaceDb::open_test_db("imports_read_vscode_history_into_zed_recent_workspaces")
                .await;
        assert_eq!(
            apply_zed_recent_plan(db.clone(), plan.add_zed_recent)
                .await
                .unwrap(),
            2
        );

        let recents = db.recent_project_workspaces(fs.as_ref()).await.unwrap();
        assert_eq!(recents.len(), 2);
        assert_eq!(recents[0].location, SerializedWorkspaceLocation::Local);
        assert_eq!(
            recents[0].paths.paths(),
            &[PathBuf::from("/Users/example/project")]
        );
        assert_eq!(
            recents[1].location,
            SerializedWorkspaceLocation::Remote(RemoteConnectionOptions::Ssh(
                SshConnectionOptions {
                    host: "example.com".into(),
                    username: Some("me".to_owned()),
                    port: Some(2222),
                    ..Default::default()
                },
            ))
        );
        assert_eq!(
            recents[1].paths.paths(),
            &[PathBuf::from("/home/me/project")]
        );
    }

    #[test]
    fn reads_vscode_workspace_storage_when_global_recent_history_is_empty() {
        let profile = tempfile::TempDir::new().unwrap();
        let user_dir = profile.path().join("Code").join("User");
        let global_storage_dir = user_dir.join("globalStorage");
        let workspace_storage_dir = user_dir.join("workspaceStorage");
        fs::create_dir_all(&global_storage_dir).unwrap();
        fs::create_dir_all(workspace_storage_dir.join("local")).unwrap();
        fs::create_dir_all(workspace_storage_dir.join("remote")).unwrap();

        let state_db_path = global_storage_dir.join("state.vscdb");
        empty_sqlite_state(&state_db_path);
        fs::write(
            workspace_storage_dir.join("local").join("workspace.json"),
            r#"{"folder":"file:///Users/example/project"}"#,
        )
        .unwrap();
        fs::write(
            workspace_storage_dir.join("remote").join("workspace.json"),
            r#"{"folder":"vscode-remote://ssh-remote%2B7b22686f73744e616d65223a224e6f646531227d/home/node1/project"}"#,
        )
        .unwrap();

        let snapshot = read_vscode_history(&VsCodeHistoryStore {
            app_name: "fixture",
            state_db_path,
            process_names: &[],
        })
        .unwrap();

        assert_eq!(snapshot.entries.len(), 2);
        assert!(snapshot.entries.contains(&ProjectHistoryEntry::Local {
            paths: vec![PathBuf::from("/Users/example/project")]
        }));
        assert!(snapshot.entries.contains(&ProjectHistoryEntry::Ssh {
            host: "Node1".to_owned(),
            username: None,
            port: None,
            paths: vec!["/home/node1/project".to_owned()],
        }));
    }

    #[test]
    fn sync_exports_zed_entry_when_vscode_only_has_fallback_history() {
        let profile = tempfile::TempDir::new().unwrap();
        let user_dir = profile.path().join("Code").join("User");
        let global_storage_dir = user_dir.join("globalStorage");
        let workspace_storage_dir = user_dir.join("workspaceStorage").join("project");
        fs::create_dir_all(&global_storage_dir).unwrap();
        fs::create_dir_all(&workspace_storage_dir).unwrap();

        let state_db_path = global_storage_dir.join("state.vscdb");
        empty_sqlite_state(&state_db_path);
        fs::write(
            workspace_storage_dir.join("workspace.json"),
            r#"{"folder":"file:///Users/example/project"}"#,
        )
        .unwrap();

        let entry = ProjectHistoryEntry::Local {
            paths: vec![PathBuf::from("/Users/example/project")],
        };
        let vscode_snapshot = read_vscode_history(&VsCodeHistoryStore {
            app_name: "fixture",
            state_db_path,
            process_names: &[],
        })
        .unwrap();

        let plan = build_sync_plan(
            VsCodeHistorySyncMode::Sync,
            &ZedHistorySnapshot {
                recent_entries: vec![entry.clone()],
                remote_entries: Vec::new(),
            },
            &vscode_snapshot,
        );

        assert_eq!(vscode_snapshot.entries, vec![entry.clone()]);
        assert!(vscode_snapshot.writable_recent_entries.is_empty());
        assert_eq!(plan.add_vscode_recent, vec![entry]);
        assert!(plan.add_zed_recent.is_empty());
    }

    #[test]
    fn reads_workspace_storage_order_before_profile_association_fallbacks() {
        let profile = tempfile::TempDir::new().unwrap();
        let user_dir = profile.path().join("Code").join("User");
        let global_storage_dir = user_dir.join("globalStorage");
        let workspace_storage_dir = user_dir.join("workspaceStorage");
        fs::create_dir_all(&global_storage_dir).unwrap();
        fs::create_dir_all(workspace_storage_dir.join("older")).unwrap();
        fs::create_dir_all(workspace_storage_dir.join("recent")).unwrap();

        let state_db_path = global_storage_dir.join("state.vscdb");
        empty_sqlite_state(&state_db_path);
        let older_workspace = workspace_storage_dir.join("older").join("workspace.json");
        let recent_workspace = workspace_storage_dir.join("recent").join("workspace.json");
        fs::write(
            &older_workspace,
            r#"{"folder":"file:///Users/example/a-older"}"#,
        )
        .unwrap();
        fs::write(
            &recent_workspace,
            r#"{"folder":"file:///Users/example/z-recent"}"#,
        )
        .unwrap();
        set_modified_time(&older_workspace, 1000);
        set_modified_time(&recent_workspace, 2000);
        fs::write(
            global_storage_dir.join("storage.json"),
            r#"{
                "profileAssociations": {
                    "workspaces": {
                        "file:///Users/example/a-older": "__default__profile__",
                        "file:///Users/example/z-recent": "__default__profile__",
                        "file:///Users/example/profile-only": "__default__profile__"
                    }
                }
            }"#,
        )
        .unwrap();

        let snapshot = read_vscode_history(&VsCodeHistoryStore {
            app_name: "fixture",
            state_db_path,
            process_names: &[],
        })
        .unwrap();

        assert_eq!(
            snapshot.entries,
            vec![
                ProjectHistoryEntry::Local {
                    paths: vec![PathBuf::from("/Users/example/z-recent")]
                },
                ProjectHistoryEntry::Local {
                    paths: vec![PathBuf::from("/Users/example/a-older")]
                },
                ProjectHistoryEntry::Local {
                    paths: vec![PathBuf::from("/Users/example/profile-only")]
                }
            ]
        );
    }

    #[test]
    fn reads_vscode_global_storage_profile_associations() {
        let profile = tempfile::TempDir::new().unwrap();
        let global_storage_dir = profile
            .path()
            .join("Code")
            .join("User")
            .join("globalStorage");
        fs::create_dir_all(&global_storage_dir).unwrap();

        let state_db_path = global_storage_dir.join("state.vscdb");
        empty_sqlite_state(&state_db_path);
        fs::write(
            global_storage_dir.join("storage.json"),
            r#"{
                "profileAssociations": {
                    "workspaces": {
                        "file:///Users/example/project": "__default__profile__",
                        "vscode-remote://ssh-remote%2B7b22686f73744e616d65223a224e6f646531227d/home/node1/project": "__default__profile__"
                    }
                }
            }"#,
        )
        .unwrap();

        let snapshot = read_vscode_history(&VsCodeHistoryStore {
            app_name: "fixture",
            state_db_path,
            process_names: &[],
        })
        .unwrap();

        assert_eq!(snapshot.entries.len(), 2);
        assert!(snapshot.entries.contains(&ProjectHistoryEntry::Local {
            paths: vec![PathBuf::from("/Users/example/project")]
        }));
        assert!(snapshot.entries.contains(&ProjectHistoryEntry::Ssh {
            host: "Node1".to_owned(),
            username: None,
            port: None,
            paths: vec!["/home/node1/project".to_owned()],
        }));
    }

    #[test]
    fn merges_remote_settings_without_duplicate_projects() {
        let mut settings = RemoteSettingsContent::default();
        let entry = ProjectHistoryEntry::Ssh {
            host: "example.com".to_owned(),
            username: Some("me".to_owned()),
            port: Some(22),
            paths: vec!["/repo".to_owned()],
        };

        assert_eq!(merge_remote_settings(&mut settings, &[entry.clone()]), 1);
        assert_eq!(merge_remote_settings(&mut settings, &[entry]), 0);

        let connections = settings.ssh_connections.unwrap();
        assert_eq!(connections.len(), 1);
        assert_eq!(connections[0].projects.len(), 1);
    }

    #[test]
    fn vscode_history_round_trips_through_sqlite() {
        let mut history = VsCodeRecentlyOpened::default();
        history.extra.insert("customRoot".to_owned(), json!(true));
        history.entries.push(VsCodeRecentEntry {
            folder_uri: Some("file:///tmp/existing".to_owned()),
            extra: Map::from_iter([("customEntry".to_owned(), json!("keep"))]),
            ..Default::default()
        });
        let file = sqlite_state_with_history(&history);
        let store = VsCodeHistoryStore {
            app_name: "fixture",
            state_db_path: file.path().to_path_buf(),
            process_names: &[],
        };

        let backups = write_vscode_history(
            &store,
            &[ProjectHistoryEntry::Local {
                paths: vec![PathBuf::from("/tmp/project")],
            }],
        )
        .unwrap();
        assert!(!backups.is_empty());

        let updated = read_vscode_history(&store).unwrap();
        assert_eq!(
            updated.entries,
            vec![
                ProjectHistoryEntry::Local {
                    paths: vec![PathBuf::from("/tmp/project")]
                },
                ProjectHistoryEntry::Local {
                    paths: vec![PathBuf::from("/tmp/existing")]
                }
            ]
        );

        let raw = read_vscode_recently_opened(file.path()).unwrap();
        assert_eq!(raw.extra.get("customRoot"), Some(&json!(true)));
        assert_eq!(
            raw.entries[1].extra.get("customEntry"),
            Some(&json!("keep"))
        );
    }
}
