//! 运行产物维护：默认审计目录保留清理、旧布局迁移与更新器瞬态文件清理。
//!
//! 维护动作只按严格命名规则处理程序生成的普通文件；不触碰配置、凭据、known_hosts、
//! 用户手工 `.bak` 或其他无关文件。启动与显式 `gc` 共用同一套规划/执行逻辑：
//! 单个文件失败被记录为 skipped 并继续，不阻断启动；`--dry-run` 不创建目录、不移动、
//! 不删除任何文件。

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::audit::{self, AuditSettings};
use crate::config;
use crate::update;

/// `gc` 子命令选项。
#[derive(Debug, Clone, Default)]
pub struct GcOptions {
    pub dry_run: bool,
    pub audit_dir: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigrationRecord {
    pub from: PathBuf,
    pub to: PathBuf,
    pub kind: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditRemoval {
    pub path: PathBuf,
    pub bytes: u64,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkippedAction {
    pub path: PathBuf,
    pub action: String,
    pub reason: String,
}

/// 一次维护/清理的结构化结果；启动时只用 warnings 渲染 stderr 提示。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MaintenanceReport {
    pub dry_run: bool,
    pub migrated: Vec<MigrationRecord>,
    pub audit_removed: Vec<AuditRemoval>,
    pub update_removed: Vec<PathBuf>,
    pub skipped: Vec<SkippedAction>,
    pub notes: Vec<String>,
    pub warnings: Vec<String>,
}

impl MaintenanceReport {
    /// 启动时的警告列表：目录读取警告 + 每个跳过动作；成功项保持安静。
    pub fn startup_warnings(&self) -> Vec<String> {
        let mut messages = self.warnings.clone();
        for skipped in &self.skipped {
            messages.push(format!(
                "{} {} 失败：{}",
                skipped.action,
                skipped.path.display(),
                skipped.reason
            ));
        }
        messages
    }

    /// `gc` 的可读摘要，包含迁移、删除、跳过与字节数。
    pub fn render_gc(&self) -> String {
        let mut out = String::new();
        out.push_str(if self.dry_run {
            "清理预览（dry-run，不修改任何文件）\n"
        } else {
            "清理完成\n"
        });
        out.push_str(&format!("迁移: {} 个\n", self.migrated.len()));
        for migration in &self.migrated {
            out.push_str(&format!(
                "  {} -> {}（{}）\n",
                migration.from.display(),
                migration.to.display(),
                migration.kind
            ));
        }
        let audit_bytes: u64 = self
            .audit_removed
            .iter()
            .fold(0u64, |sum, item| sum.saturating_add(item.bytes));
        let audit_label = if self.dry_run {
            "计划删除审计文件"
        } else {
            "删除审计文件"
        };
        out.push_str(&format!(
            "{audit_label}: {} 个（{audit_bytes} 字节）\n",
            self.audit_removed.len()
        ));
        for removal in &self.audit_removed {
            out.push_str(&format!(
                "  {}（{}，{} 字节）\n",
                removal.path.display(),
                removal.reason,
                removal.bytes
            ));
        }
        let update_label = if self.dry_run {
            "计划删除更新器瞬态文件"
        } else {
            "删除更新器瞬态文件"
        };
        out.push_str(&format!(
            "{update_label}: {} 个\n",
            self.update_removed.len()
        ));
        for path in &self.update_removed {
            out.push_str(&format!("  {}\n", path.display()));
        }
        out.push_str(&format!("跳过: {} 个\n", self.skipped.len()));
        for skipped in &self.skipped {
            out.push_str(&format!(
                "  {} {}：{}\n",
                skipped.action,
                skipped.path.display(),
                skipped.reason
            ));
        }
        for note in &self.notes {
            out.push_str(&format!("说明：{note}\n"));
        }
        for warning in &self.warnings {
            out.push_str(&format!("警告：{warning}\n"));
        }
        out
    }
}

#[derive(Clone)]
struct PendingMigration {
    from: PathBuf,
    to: PathBuf,
    conflict_dir: PathBuf,
    kind: String,
}

#[derive(Debug)]
enum MoveFailure {
    DestinationExists,
    Failed(String),
}

#[derive(Clone)]
struct AuditCandidate {
    path: PathBuf,
    bytes: u64,
    modified: SystemTime,
    pid: u32,
}

struct RunRequest {
    state_root: Option<PathBuf>,
    executable: Option<PathBuf>,
    audit: AuditSettings,
    now: SystemTime,
    current_pid: u32,
    dry_run: bool,
    explicit_audit_dir: Option<PathBuf>,
}

/// 启动维护：在默认审计布局下迁移旧文件、按保留策略清理默认审计目录、清理更新器瞬态文件。
pub fn startup_for_current(audit: &AuditSettings) -> MaintenanceReport {
    let Some(home) = config::home_dir() else {
        let mut report = MaintenanceReport::default();
        report
            .warnings
            .push("无法确定家目录，跳过启动文件维护".to_string());
        return report;
    };
    let request = RunRequest {
        state_root: Some(home.join(".ssh_bridge")),
        executable: std::env::current_exe().ok(),
        audit: audit.clone(),
        now: SystemTime::now(),
        current_pid: std::process::id(),
        dry_run: false,
        explicit_audit_dir: None,
    };
    run_request(&request)
}

/// 显式 `gc`：默认执行完整维护；`--audit-dir` 时只处理显式目录中的生成审计文件。
pub fn gc_for_current(
    audit: &AuditSettings,
    options: &GcOptions,
) -> Result<MaintenanceReport, String> {
    if let Some(dir) = &options.audit_dir {
        let metadata = fs::metadata(dir)
            .map_err(|error| format!("显式审计目录 {} 不可用：{error}", dir.display()))?;
        if !metadata.is_dir() {
            return Err(format!("显式审计目录 {} 不是目录", dir.display()));
        }
        let request = RunRequest {
            state_root: None,
            executable: None,
            audit: audit.clone(),
            now: SystemTime::now(),
            current_pid: std::process::id(),
            dry_run: options.dry_run,
            explicit_audit_dir: Some(dir.clone()),
        };
        return Ok(run_request(&request));
    }
    let home =
        config::home_dir().ok_or_else(|| "无法确定家目录，不能定位默认状态目录".to_string())?;
    let request = RunRequest {
        state_root: Some(home.join(".ssh_bridge")),
        executable: std::env::current_exe().ok(),
        audit: audit.clone(),
        now: SystemTime::now(),
        current_pid: std::process::id(),
        dry_run: options.dry_run,
        explicit_audit_dir: None,
    };
    Ok(run_request(&request))
}

fn run_request(request: &RunRequest) -> MaintenanceReport {
    let mut report = MaintenanceReport {
        dry_run: request.dry_run,
        ..MaintenanceReport::default()
    };

    if let Some(dir) = &request.explicit_audit_dir {
        report.notes.push(format!(
            "仅处理显式审计目录 {}（不执行状态迁移与更新器文件清理）",
            dir.display()
        ));
        plan_and_execute_audit_cleanup(
            dir,
            &request.audit,
            request.now,
            request.current_pid,
            request.dry_run,
            &mut report,
        );
        return report;
    }

    let Some(state_root) = &request.state_root else {
        return report;
    };
    let default_path = audit::default_path_for_root(state_root, request.current_pid);
    let default_layout = request.audit.path == default_path;

    if default_layout {
        let migrations = plan_migrations(state_root, request.executable.as_deref(), &mut report);
        execute_migrations(&migrations, request.dry_run, &mut report);
        let audit_dir = state_root.join("audit");
        let mut candidates = scan_audit_dir(&audit_dir, &mut report);
        if request.dry_run {
            // dry-run 不移动文件；把将迁入 audit 目录的旧文件按源元数据并入预览。
            for migration in &migrations {
                if migration.to.parent() != Some(audit_dir.as_path()) {
                    continue;
                }
                let Some(pid) = migration
                    .to
                    .file_name()
                    .and_then(|name| name.to_str())
                    .and_then(audit_pid_from_name)
                else {
                    continue;
                };
                if let Ok(metadata) = fs::metadata(&migration.from)
                    && let Ok(modified) = metadata.modified()
                {
                    candidates.insert(
                        migration.to.clone(),
                        AuditCandidate {
                            path: migration.to.clone(),
                            bytes: metadata.len(),
                            modified,
                            pid,
                        },
                    );
                }
            }
        }
        let removals =
            plan_audit_removals(candidates, &request.audit, request.now, request.current_pid);
        execute_audit_removals(removals, request.dry_run, &mut report);
    } else {
        report.notes.push(format!(
            "当前审计路径不是默认路径，跳过自动迁移与审计保留清理：{}",
            request.audit.path.display()
        ));
    }

    if let Some(executable) = request.executable.as_deref() {
        cleanup_update_transients(executable, request.dry_run, &mut report);
    }
    report
}

fn audit_pid_from_name(name: &str) -> Option<u32> {
    let rest = name.strip_prefix("audit-")?;
    let digits = rest
        .strip_suffix(".jsonl")
        .or_else(|| rest.strip_suffix(".jsonl.1"))?;
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    digits.parse::<u32>().ok()
}

fn plan_migrations(
    state_root: &Path,
    executable: Option<&Path>,
    report: &mut MaintenanceReport,
) -> Vec<PendingMigration> {
    let audit_dir = state_root.join("audit");
    let legacy_dir = state_root.join("legacy");
    let legacy_audit_dir = legacy_dir.join("audit");
    let mut planned_destinations = BTreeSet::new();
    let mut plan = Vec::new();

    if state_root.is_dir() {
        match fs::read_dir(state_root) {
            Ok(entries) => {
                for entry in entries.flatten() {
                    let name = entry.file_name();
                    let Some(name) = name.to_str() else {
                        continue;
                    };
                    let Ok(file_type) = entry.file_type() else {
                        report.warnings.push(format!(
                            "无法检查旧状态文件类型：{}/{}",
                            state_root.display(),
                            name
                        ));
                        continue;
                    };
                    if !file_type.is_file() {
                        continue;
                    }
                    if audit_pid_from_name(name).is_some() {
                        let direct_destination = audit_dir.join(name);
                        let destination = if direct_destination.exists() {
                            unique_destination(&legacy_audit_dir, name, &planned_destinations)
                        } else {
                            direct_destination
                        };
                        planned_destinations.insert(destination.clone());
                        plan.push(PendingMigration {
                            from: entry.path(),
                            to: destination,
                            conflict_dir: legacy_audit_dir.clone(),
                            kind: "旧审计文件".to_string(),
                        });
                    } else if name == "audit.jsonl" || name == "audit.jsonl.1" {
                        let destination =
                            unique_destination(&legacy_dir, name, &planned_destinations);
                        planned_destinations.insert(destination.clone());
                        plan.push(PendingMigration {
                            from: entry.path(),
                            to: destination,
                            conflict_dir: legacy_dir.clone(),
                            kind: if name == "audit.jsonl" {
                                "旧单文件审计".to_string()
                            } else {
                                "旧单文件审计轮转".to_string()
                            },
                        });
                    }
                }
            }
            Err(error) => report.warnings.push(format!(
                "无法读取状态目录 {} 以迁移旧文件：{error}",
                state_root.display()
            )),
        }
    }

    if let Some(executable) = executable
        && let Some(exe_dir) = executable.parent()
    {
        let config_local = exe_dir.join("config.local.json");
        if fs::symlink_metadata(&config_local)
            .map(|metadata| metadata.is_file())
            .unwrap_or(false)
        {
            let destination = unique_destination(
                &legacy_dir,
                "tools-config.local.json",
                &planned_destinations,
            );
            planned_destinations.insert(destination.clone());
            plan.push(PendingMigration {
                from: config_local,
                to: destination,
                conflict_dir: legacy_dir.clone(),
                kind: "旧本地配置".to_string(),
            });
        }
    }

    plan.sort_by(|a, b| a.from.cmp(&b.from));
    plan
}

fn unique_destination(dir: &Path, name: &str, planned: &BTreeSet<PathBuf>) -> PathBuf {
    let first = dir.join(name);
    if !first.exists() && !planned.contains(&first) {
        return first;
    }
    for suffix in 1u64.. {
        let candidate = dir.join(format!("{name}.{suffix}"));
        if !candidate.exists() && !planned.contains(&candidate) {
            return candidate;
        }
    }
    dir.join(format!("{name}.overflow"))
}

fn execute_migrations(
    migrations: &[PendingMigration],
    dry_run: bool,
    report: &mut MaintenanceReport,
) {
    for migration in migrations {
        if dry_run {
            report.migrated.push(MigrationRecord {
                from: migration.from.clone(),
                to: migration.to.clone(),
                kind: migration.kind.clone(),
            });
            continue;
        }
        let mut destination = migration.to.clone();
        let mut handled = false;
        for _ in 0..4 {
            let Some(parent) = destination.parent() else {
                report.skipped.push(SkippedAction {
                    path: migration.from.clone(),
                    action: "迁移".to_string(),
                    reason: format!("目标没有父目录：{}", destination.display()),
                });
                handled = true;
                break;
            };
            if let Err(error) = fs::create_dir_all(parent) {
                report.skipped.push(SkippedAction {
                    path: migration.from.clone(),
                    action: "迁移".to_string(),
                    reason: format!("无法创建目标目录 {}：{error}", parent.display()),
                });
                handled = true;
                break;
            }
            match move_file_without_overwrite(&migration.from, &destination) {
                Ok(()) => {
                    report.migrated.push(MigrationRecord {
                        from: migration.from.clone(),
                        to: destination.clone(),
                        kind: migration.kind.clone(),
                    });
                    handled = true;
                    break;
                }
                Err(MoveFailure::DestinationExists) => {
                    let source_name = migration
                        .from
                        .file_name()
                        .and_then(|name| name.to_str())
                        .unwrap_or("migrated");
                    destination =
                        unique_destination(&migration.conflict_dir, source_name, &BTreeSet::new());
                }
                Err(MoveFailure::Failed(reason)) => {
                    report.skipped.push(SkippedAction {
                        path: migration.from.clone(),
                        action: "迁移".to_string(),
                        reason,
                    });
                    handled = true;
                    break;
                }
            }
        }
        if !handled {
            report.skipped.push(SkippedAction {
                path: migration.from.clone(),
                action: "迁移".to_string(),
                reason: format!(
                    "多次冲突后仍无法选择唯一目标（最后尝试：{}）",
                    destination.display()
                ),
            });
        }
    }
}

/// 迁移单个文件且绝不覆盖目标：同卷优先硬链接后删除源，跨卷/不支持硬链接时
/// 用 `create_new` 复制并恢复 mtime，任何失败清理半成品目标。
fn move_file_without_overwrite(from: &Path, to: &Path) -> Result<(), MoveFailure> {
    match fs::hard_link(from, to) {
        Ok(()) => match fs::remove_file(from) {
            Ok(()) => Ok(()),
            Err(error) => {
                let _ = fs::remove_file(to);
                Err(MoveFailure::Failed(format!(
                    "硬链接已建立但删除源文件失败（{error}）：{}",
                    from.display()
                )))
            }
        },
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            Err(MoveFailure::DestinationExists)
        }
        Err(link_error) => match copy_file_new(from, to) {
            Ok(()) => match fs::remove_file(from) {
                Ok(()) => Ok(()),
                Err(error) => {
                    let _ = fs::remove_file(to);
                    Err(MoveFailure::Failed(format!(
                        "复制已建立但删除源文件失败（{error}）：{}",
                        from.display()
                    )))
                }
            },
            Err(MoveFailure::DestinationExists) => Err(MoveFailure::DestinationExists),
            Err(MoveFailure::Failed(copy_error)) => Err(MoveFailure::Failed(format!(
                "硬链接失败（{link_error}），复制失败：{copy_error}"
            ))),
        },
    }
}

fn copy_file_new(from: &Path, to: &Path) -> Result<(), MoveFailure> {
    let mut source = fs::File::open(from)
        .map_err(|error| MoveFailure::Failed(format!("无法打开源文件：{error}")))?;
    let metadata = source
        .metadata()
        .map_err(|error| MoveFailure::Failed(format!("无法读取源文件元数据：{error}")))?;
    let mut destination = match fs::OpenOptions::new().write(true).create_new(true).open(to) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            return Err(MoveFailure::DestinationExists);
        }
        Err(error) => {
            return Err(MoveFailure::Failed(format!(
                "无法创建目标文件 {}：{error}",
                to.display()
            )));
        }
    };
    let copy_result = (|| -> Result<(), String> {
        std::io::copy(&mut source, &mut destination)
            .map_err(|error| format!("写入目标文件失败：{error}"))?;
        if let Ok(modified) = metadata.modified() {
            destination
                .set_modified(modified)
                .map_err(|error| format!("恢复修改时间失败：{error}"))?;
        }
        Ok(())
    })();
    if let Err(reason) = copy_result {
        let _ = fs::remove_file(to);
        return Err(MoveFailure::Failed(reason));
    }
    Ok(())
}

fn scan_audit_dir(dir: &Path, report: &mut MaintenanceReport) -> BTreeMap<PathBuf, AuditCandidate> {
    let mut candidates = BTreeMap::new();
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return candidates,
        Err(error) => {
            report
                .warnings
                .push(format!("无法读取审计目录 {}：{error}", dir.display()));
            return candidates;
        }
    };
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                report
                    .warnings
                    .push(format!("读取审计目录 {} 条目失败：{error}", dir.display()));
                continue;
            }
        };
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        let Some(pid) = audit_pid_from_name(name_str) else {
            continue;
        };
        let file_type = match entry.file_type() {
            Ok(file_type) => file_type,
            Err(error) => {
                report.skipped.push(SkippedAction {
                    path: entry.path(),
                    action: "检查审计文件".to_string(),
                    reason: error.to_string(),
                });
                continue;
            }
        };
        if !file_type.is_file() {
            // 同名目录/符号链接不按生成审计文件处理，也不删除。
            continue;
        }
        let metadata = match entry.metadata() {
            Ok(metadata) => metadata,
            Err(error) => {
                report.skipped.push(SkippedAction {
                    path: entry.path(),
                    action: "读取审计文件".to_string(),
                    reason: error.to_string(),
                });
                continue;
            }
        };
        let modified = match metadata.modified() {
            Ok(modified) => modified,
            Err(error) => {
                report.skipped.push(SkippedAction {
                    path: entry.path(),
                    action: "读取审计时间".to_string(),
                    reason: error.to_string(),
                });
                continue;
            }
        };
        candidates.insert(
            entry.path(),
            AuditCandidate {
                path: entry.path(),
                bytes: metadata.len(),
                modified,
                pid,
            },
        );
    }
    candidates
}

fn plan_audit_removals(
    candidates: BTreeMap<PathBuf, AuditCandidate>,
    settings: &AuditSettings,
    now: SystemTime,
    current_pid: u32,
) -> Vec<AuditRemoval> {
    let mut marked = BTreeSet::new();
    let mut removals = Vec::new();

    if settings.retention_days > 0 {
        let max_age = Duration::from_secs(settings.retention_days.saturating_mul(86_400));
        for candidate in candidates.values() {
            if candidate.pid == current_pid {
                continue;
            }
            let age = now
                .duration_since(candidate.modified)
                .unwrap_or(Duration::ZERO);
            if age >= max_age {
                marked.insert(candidate.path.clone());
                removals.push(AuditRemoval {
                    path: candidate.path.clone(),
                    bytes: candidate.bytes,
                    reason: "超过保留天数".to_string(),
                });
            }
        }
    }

    if settings.max_total_bytes > 0 {
        let mut remaining = candidates
            .values()
            .filter(|candidate| !marked.contains(&candidate.path))
            .fold(0u64, |sum, candidate| sum.saturating_add(candidate.bytes));
        let mut ordered: Vec<&AuditCandidate> = candidates
            .values()
            .filter(|candidate| candidate.pid != current_pid && !marked.contains(&candidate.path))
            .collect();
        ordered.sort_by(|left, right| {
            left.modified
                .cmp(&right.modified)
                .then_with(|| left.path.cmp(&right.path))
        });
        for candidate in ordered {
            if remaining <= settings.max_total_bytes {
                break;
            }
            marked.insert(candidate.path.clone());
            removals.push(AuditRemoval {
                path: candidate.path.clone(),
                bytes: candidate.bytes,
                reason: "超过总量上限".to_string(),
            });
            remaining = remaining.saturating_sub(candidate.bytes);
        }
    }

    removals.sort_by(|left, right| left.path.cmp(&right.path));
    removals
}

fn plan_and_execute_audit_cleanup(
    dir: &Path,
    settings: &AuditSettings,
    now: SystemTime,
    current_pid: u32,
    dry_run: bool,
    report: &mut MaintenanceReport,
) {
    let candidates = scan_audit_dir(dir, report);
    let removals = plan_audit_removals(candidates, settings, now, current_pid);
    execute_audit_removals(removals, dry_run, report);
}

fn execute_audit_removals(
    removals: Vec<AuditRemoval>,
    dry_run: bool,
    report: &mut MaintenanceReport,
) {
    for removal in removals {
        if dry_run {
            report.audit_removed.push(removal);
            continue;
        }
        match fs::remove_file(&removal.path) {
            Ok(()) => report.audit_removed.push(removal),
            Err(error) => report.skipped.push(SkippedAction {
                path: removal.path.clone(),
                action: "删除审计文件".to_string(),
                reason: error.to_string(),
            }),
        }
    }
}

fn cleanup_update_transients(executable: &Path, dry_run: bool, report: &mut MaintenanceReport) {
    for path in update::stale_update_file_paths(executable) {
        if dry_run {
            report.update_removed.push(path);
            continue;
        }
        match fs::remove_file(&path) {
            Ok(()) => report.update_removed.push(path),
            Err(error) => report.skipped.push(SkippedAction {
                path,
                action: "删除更新器瞬态文件".to_string(),
                reason: error.to_string(),
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    static NEXT_DIR: AtomicU32 = AtomicU32::new(0);

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "ssh-bridge-maintenance-{}-{}-{}",
                label,
                std::process::id(),
                NEXT_DIR.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&path).expect("创建维护测试临时目录");
            Self { path }
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn now_epoch() -> SystemTime {
        SystemTime::now()
    }

    #[test]
    fn audit_name_matching_accepts_only_generated_names() {
        assert_eq!(audit_pid_from_name("audit-123.jsonl"), Some(123));
        assert_eq!(audit_pid_from_name("audit-42.jsonl.1"), Some(42));
        assert_eq!(audit_pid_from_name("audit-abc.jsonl"), None);
        assert_eq!(audit_pid_from_name("audit-1.txt"), None);
        assert_eq!(audit_pid_from_name("audit-1.jsonl.2"), None);
        assert_eq!(audit_pid_from_name("audit-.jsonl"), None);
        assert_eq!(audit_pid_from_name("audit-1.jsonl.bak"), None);
    }

    #[test]
    fn retention_plans_age_then_total_and_never_current_pid() {
        let now = now_epoch();
        let old = now - Duration::from_secs(40 * 86_400);
        let recent = now - Duration::from_secs(86_400);
        let settings = AuditSettings {
            path: PathBuf::from("/unused/audit-1.jsonl"),
            max_bytes: 1024,
            retention_days: 30,
            max_total_bytes: 40,
        };
        let mut candidates = BTreeMap::new();
        for (name, bytes, modified, pid) in [
            ("audit-1.jsonl", 60, old, 1),
            ("audit-2.jsonl", 30, recent, 2),
            ("audit-3.jsonl.1", 30, recent, 3),
            ("audit-4.jsonl", 100, recent, 4),
        ] {
            let path = PathBuf::from(name);
            candidates.insert(
                path.clone(),
                AuditCandidate {
                    path,
                    bytes,
                    modified,
                    pid,
                },
            );
        }
        let removals = plan_audit_removals(candidates, &settings, now, 4);
        let names: Vec<String> = removals
            .iter()
            .map(|item| item.path.display().to_string())
            .collect();
        assert!(names.contains(&"audit-1.jsonl".to_string()), "{names:?}");
        assert!(
            !names.contains(&"audit-4.jsonl".to_string()),
            "当前 PID 必须保留：{names:?}"
        );
        let reason_old = removals
            .iter()
            .find(|item| item.path == Path::new("audit-1.jsonl"))
            .map(|item| item.reason.as_str());
        assert_eq!(reason_old, Some("超过保留天数"));
        // 删除 1 后剩 30+30+100=160 > 40；按旧到新继续删，当前 PID 永远保留。
        assert!(
            removals
                .iter()
                .any(|item| item.path == Path::new("audit-2.jsonl"))
        );
        assert!(
            removals
                .iter()
                .any(|item| item.path == Path::new("audit-3.jsonl.1"))
        );
    }

    #[test]
    fn zero_retention_dimensions_disable_cleanup_but_current_file_stays() {
        let now = now_epoch();
        let old = now - Duration::from_secs(400 * 86_400);
        let settings = AuditSettings {
            path: PathBuf::from("/unused/audit-1.jsonl"),
            max_bytes: 1024,
            retention_days: 0,
            max_total_bytes: 0,
        };
        let mut candidates = BTreeMap::new();
        for (name, pid) in [("audit-1.jsonl", 1), ("audit-2.jsonl", 2)] {
            let path = PathBuf::from(name);
            candidates.insert(
                path.clone(),
                AuditCandidate {
                    path,
                    bytes: 100,
                    modified: old,
                    pid,
                },
            );
        }
        let removals = plan_audit_removals(candidates, &settings, now, 1);
        assert!(removals.is_empty(), "0/0 应关闭全部清理：{removals:?}");
    }

    #[test]
    fn total_limit_keeps_current_file_even_when_it_exceeds_limit() {
        let now = now_epoch();
        let settings = AuditSettings {
            path: PathBuf::from("/unused/audit-1.jsonl"),
            max_bytes: 1024,
            retention_days: 30,
            max_total_bytes: 10,
        };
        let path_current = PathBuf::from("audit-1.jsonl");
        let path_old = PathBuf::from("audit-2.jsonl");
        let mut candidates = BTreeMap::new();
        candidates.insert(
            path_current.clone(),
            AuditCandidate {
                path: path_current,
                bytes: 100,
                modified: now,
                pid: 1,
            },
        );
        candidates.insert(
            path_old.clone(),
            AuditCandidate {
                path: path_old.clone(),
                bytes: 5,
                modified: now - Duration::from_secs(86_400),
                pid: 2,
            },
        );
        let removals = plan_audit_removals(candidates, &settings, now, 1);
        assert_eq!(removals.len(), 1);
        assert_eq!(removals[0].path, path_old);
    }

    #[test]
    fn dry_run_plans_migration_and_cleanup_without_touching_files() {
        let temp = TempDir::new("dry-run");
        let state_root = temp.path.join("state");
        let audit_dir = state_root.join("audit");
        fs::create_dir_all(&audit_dir).unwrap();
        let old_root = state_root.join("audit-7.jsonl");
        fs::write(&old_root, b"legacy").unwrap();
        let old_single = state_root.join("audit.jsonl");
        fs::write(&old_single, b"single").unwrap();
        let old_single_rotated = state_root.join("audit.jsonl.1");
        fs::write(&old_single_rotated, b"single-old").unwrap();
        let legacy_file = audit_dir.join("audit-8.jsonl");
        fs::write(&legacy_file, b"old").unwrap();
        set_old_mtime(&legacy_file, 40 * 86_400);
        let exe = temp.path.join("tools").join("ssh-bridge.exe");
        fs::create_dir_all(exe.parent().unwrap()).unwrap();
        fs::write(&exe, b"exe").unwrap();
        let local_config = exe.parent().unwrap().join("config.local.json");
        fs::write(&local_config, b"{}").unwrap();
        let transient = exe
            .parent()
            .unwrap()
            .join("ssh-bridge.old-deadbeefcafe.exe");
        fs::write(&transient, b"old exe").unwrap();

        let audit = AuditSettings {
            path: audit::default_path_for_root(&state_root, 99),
            max_bytes: 1024,
            retention_days: 30,
            max_total_bytes: 50 * 1024 * 1024,
        };
        let request = RunRequest {
            state_root: Some(state_root.clone()),
            executable: Some(exe.clone()),
            audit,
            now: now_epoch(),
            current_pid: 99,
            dry_run: true,
            explicit_audit_dir: None,
        };
        let report = run_request(&request);
        assert!(report.dry_run);
        assert!(old_root.exists());
        assert!(old_single.exists());
        assert!(old_single_rotated.exists());
        assert!(legacy_file.exists());
        assert!(transient.exists());
        assert_eq!(report.migrated.len(), 4);
        assert_eq!(report.audit_removed.len(), 1);
        assert_eq!(report.update_removed.len(), 1);
        assert!(!state_root.join("legacy").exists(), "dry-run 不应建目录");

        let request = RunRequest {
            dry_run: false,
            ..request
        };
        let report = run_request(&request);
        assert!(!old_root.exists());
        assert!(state_root.join("audit").join("audit-7.jsonl").exists());
        assert!(state_root.join("legacy").join("audit.jsonl").exists());
        assert!(state_root.join("legacy").join("audit.jsonl.1").exists());
        assert!(
            state_root
                .join("legacy")
                .join("tools-config.local.json")
                .exists()
        );
        assert!(!legacy_file.exists(), "过期审计应被清理");
        assert!(!transient.exists(), "瞬态更新文件应被清理");
        assert_eq!(report.migrated.len(), 4);
        assert_eq!(report.audit_removed.len(), 1);
    }

    #[test]
    fn migration_execution_never_overwrites_and_continues_after_failure() {
        let temp = TempDir::new("no-overwrite");
        let source = temp.path.join("audit-5.jsonl");
        fs::write(&source, b"new audit").unwrap();
        let audit_dir = temp.path.join("audit");
        let legacy_audit_dir = temp.path.join("legacy").join("audit");
        fs::create_dir_all(&audit_dir).unwrap();
        let existing = audit_dir.join("audit-5.jsonl");
        fs::write(&existing, b"existing").unwrap();
        let migrations = vec![
            PendingMigration {
                from: temp.path.join("missing.jsonl"),
                to: legacy_audit_dir.join("missing.jsonl"),
                conflict_dir: legacy_audit_dir.clone(),
                kind: "缺失源".to_string(),
            },
            PendingMigration {
                from: source.clone(),
                to: existing.clone(),
                conflict_dir: legacy_audit_dir.clone(),
                kind: "冲突源".to_string(),
            },
        ];
        let mut report = MaintenanceReport::default();
        execute_migrations(&migrations, false, &mut report);
        assert_eq!(report.skipped.len(), 1, "{report:?}");
        assert!(report.skipped[0].path.ends_with("missing.jsonl"));
        assert_eq!(report.migrated.len(), 1, "{report:?}");
        assert_eq!(
            report.migrated[0].to,
            legacy_audit_dir.join("audit-5.jsonl")
        );
        assert_eq!(fs::read(&existing).unwrap(), b"existing");
        assert!(!source.exists());
        assert_eq!(
            fs::read(legacy_audit_dir.join("audit-5.jsonl")).unwrap(),
            b"new audit"
        );
    }

    #[test]
    fn report_renders_skipped_actions_and_startup_warnings() {
        let report = MaintenanceReport {
            skipped: vec![SkippedAction {
                path: PathBuf::from("busy.jsonl"),
                action: "删除审计文件".to_string(),
                reason: "占用".to_string(),
            }],
            warnings: vec!["目录不可读".to_string()],
            ..MaintenanceReport::default()
        };
        let startup = report.startup_warnings();
        assert!(startup.iter().any(|line| line.contains("busy.jsonl")));
        assert!(startup.iter().any(|line| line.contains("目录不可读")));
        let rendered = report.render_gc();
        assert!(rendered.contains("跳过: 1 个"), "{rendered}");
        assert!(rendered.contains("busy.jsonl"), "{rendered}");
        assert!(rendered.contains("警告：目录不可读"), "{rendered}");
    }

    #[test]
    fn copy_file_new_reports_conflict_and_preserves_mtime() {
        let temp = TempDir::new("copy-new");
        let source = temp.path.join("source.bin");
        fs::write(&source, b"payload").unwrap();
        set_old_mtime(&source, 123 * 86_400);
        let destination = temp.path.join("dest.bin");
        copy_file_new(&source, &destination).expect("新目标复制应成功");
        assert_eq!(fs::read(&destination).unwrap(), b"payload");
        let source_time = fs::metadata(&source).unwrap().modified().unwrap();
        let dest_time = fs::metadata(&destination).unwrap().modified().unwrap();
        let difference = dest_time
            .duration_since(source_time)
            .or_else(|_| source_time.duration_since(dest_time))
            .unwrap_or(Duration::ZERO);
        assert!(difference < Duration::from_secs(2), "{difference:?}");
        assert!(matches!(
            copy_file_new(&source, &destination),
            Err(MoveFailure::DestinationExists)
        ));
        assert_eq!(fs::read(&destination).unwrap(), b"payload");
    }

    #[test]
    fn migration_collision_uses_unique_legacy_name_and_custom_layout_is_skipped() {
        let temp = TempDir::new("collision");
        let state_root = temp.path.join("state");
        let audit_dir = state_root.join("audit");
        fs::create_dir_all(&audit_dir).unwrap();
        fs::write(state_root.join("audit-5.jsonl"), b"new").unwrap();
        fs::write(audit_dir.join("audit-5.jsonl"), b"existing").unwrap();
        let audit = AuditSettings {
            path: audit::default_path_for_root(&state_root, 99),
            max_bytes: 1024,
            retention_days: 30,
            max_total_bytes: 0,
        };
        let request = RunRequest {
            state_root: Some(state_root.clone()),
            executable: None,
            audit: audit.clone(),
            now: now_epoch(),
            current_pid: 99,
            dry_run: false,
            explicit_audit_dir: None,
        };
        let report = run_request(&request);
        assert_eq!(report.migrated.len(), 1);
        assert_eq!(
            report.migrated[0].to,
            state_root
                .join("legacy")
                .join("audit")
                .join("audit-5.jsonl")
        );
        assert_eq!(
            fs::read(audit_dir.join("audit-5.jsonl")).unwrap(),
            b"existing"
        );

        // 自定义审计路径：不迁移、不清理默认目录。
        let custom_root = temp.path.join("custom-state");
        fs::create_dir_all(custom_root.join("audit")).unwrap();
        fs::write(custom_root.join("audit-6.jsonl"), b"stay").unwrap();
        let custom_audit = AuditSettings {
            path: temp.path.join("custom-audit").join("audit.jsonl"),
            max_bytes: 1024,
            retention_days: 30,
            max_total_bytes: 0,
        };
        let request = RunRequest {
            state_root: Some(custom_root.clone()),
            executable: None,
            audit: custom_audit,
            now: now_epoch(),
            current_pid: 99,
            dry_run: false,
            explicit_audit_dir: None,
        };
        let report = run_request(&request);
        assert!(report.migrated.is_empty());
        assert!(custom_root.join("audit-6.jsonl").exists());
        assert!(
            report
                .notes
                .iter()
                .any(|note| note.contains("不是默认路径"))
        );
    }

    #[test]
    fn explicit_audit_dir_prunes_only_matching_regular_files() {
        let temp = TempDir::new("explicit-dir");
        let dir = temp.path.join("audit");
        fs::create_dir_all(&dir).unwrap();
        let old_file = dir.join("audit-123.jsonl");
        fs::write(&old_file, b"old").unwrap();
        set_old_mtime(&old_file, 40 * 86_400);
        let current_file = dir.join("audit-99.jsonl");
        fs::write(&current_file, b"current").unwrap();
        set_old_mtime(&current_file, 40 * 86_400);
        let unrelated = dir.join("audit-not-a-pid.jsonl");
        fs::write(&unrelated, b"keep").unwrap();
        fs::create_dir(dir.join("audit-55.jsonl")).unwrap();
        let settings = AuditSettings {
            path: PathBuf::from("unused"),
            max_bytes: 1024,
            retention_days: 30,
            max_total_bytes: 0,
        };
        let mut report = MaintenanceReport::default();
        plan_and_execute_audit_cleanup(&dir, &settings, now_epoch(), 99, false, &mut report);
        assert_eq!(report.audit_removed.len(), 1);
        assert!(!old_file.exists());
        assert!(current_file.exists());
        assert!(unrelated.exists());
        assert!(dir.join("audit-55.jsonl").is_dir());
    }

    fn set_old_mtime(path: &Path, seconds_ago: u64) {
        let file = fs::OpenOptions::new()
            .write(true)
            .open(path)
            .expect("打开待设置时间文件");
        let modified = SystemTime::now() - Duration::from_secs(seconds_ago);
        file.set_modified(modified).expect("设置旧修改时间");
    }
}
