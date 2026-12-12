//! 侧栏项目分组（docs/projects-sidebar-design.md）。
//!
//! `project` = 用户定义的手动分组（名称 + 置顶 + 手动排序 + 软删），本机数据、
//! 不参与多端同步。`project_member` = 会话归属，成员键 `(channel, chat_id)`，
//! `record_id` 是归属提交时捕获的 session 行主键（换代防线）。成员只对已落库
//! 会话存在——项目内新建对话的归属由前端 pending、在会话落库后经
//! [`ProjectStore::set_member`] 提交，占位期不写任何行。
//!
//! 会话删除路径的成员清理不在这里：`session/raw.rs::delete_session_tx`（逐条/
//! 批量/远端删除）与 `SessionStore::clear_all_sessions`（/clear 全清）在同一
//! 事务内直接 `DELETE FROM project_member`，与本模块共用同一张表。

use crate::db::{now_ms, Db};
use crate::{Result, StoreError};
use rusqlite::{params, Connection, OptionalExtension};

/// 项目下的一个成员会话。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectMember {
    pub chat_id: String,
    /// 归属提交时捕获的 session 行主键；与会话列表 join 时必须相等才渲染。
    pub record_id: i64,
}

/// 一个项目（含成员快照）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Project {
    pub id: i64,
    pub name: String,
    /// 手动排序：新项目取最小 position - 1（前插），拖拽提交全量顺序。
    pub position: i64,
    pub pinned: bool,
    /// 软删时间戳（unix ms）；`None` = 活跃项目。软删保留成员关系，恢复原样归队。
    pub deleted_at: Option<i64>,
    pub created_at: i64,
    pub updated_at: i64,
    /// 成员按加入顺序；会话行可能在读取后换代/被删，渲染侧按真实状态回退。
    pub members: Vec<ProjectMember>,
}

/// 单项目归属不变式 / 身份校验失败：会话行与操作者所见不一致。
const SESSION_CHANGED: &str = "会话记录已变化，请刷新列表后再试";
/// 项目不存在或已软删（写侧 `deleted_at IS NULL` 谓词 0 行命中）。
const PROJECT_GONE: &str = "项目不存在或已删除";

pub struct ProjectStore {
    db: Db,
}

impl ProjectStore {
    /// 共享既有库句柄（与 [`crate::session::SessionStore`] 同一连接，不另开文件）。
    pub fn new(db: Db) -> Self {
        Self { db }
    }

    /// 全部项目（含成员）。`include_deleted=false` 只返回活跃项目。
    /// 排序 `(position, id)`：恢复软删项目保留原 position，撞号时顺序仍稳定。
    pub fn list(&self, include_deleted: bool) -> Result<Vec<Project>> {
        self.db.read_snapshot(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, name, position, pinned, deleted_at, created_at, updated_at \
                 FROM project \
                 WHERE (?1 OR deleted_at IS NULL) \
                 ORDER BY position ASC, id ASC",
            )?;
            let mut projects = stmt
                .query_map(params![include_deleted], row_project)?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            // 成员一次取全（按加入顺序），在内存里分桶——项目数量是十的量级。
            let mut stmt = conn.prepare(
                "SELECT project_id, chat_id, record_id FROM project_member \
                 ORDER BY added_at ASC, rowid ASC",
            )?;
            let mut members = stmt
                .query_map([], |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        ProjectMember {
                            chat_id: row.get(1)?,
                            record_id: row.get(2)?,
                        },
                    ))
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            drop(stmt);
            for project in &mut projects {
                let pid = project.id;
                project.members = members
                    .iter_mut()
                    .filter(|(owner, _)| *owner == pid)
                    .map(|(_, member)| {
                        std::mem::replace(
                            member,
                            ProjectMember {
                                chat_id: String::new(),
                                record_id: 0,
                            },
                        )
                    })
                    .collect();
            }
            Ok(projects)
        })
    }

    /// 新建项目（名称由调用方 trim；UI 空名回退「新项目」）。前插到列表最前。
    pub fn create(&self, name: &str) -> Result<Project> {
        self.db.transaction(|tx| {
            tx.execute(
                "INSERT INTO project(name, position, pinned, created_at, updated_at) \
                 VALUES (?1, (SELECT COALESCE(MIN(position), 0) - 1 FROM project), 0, ?2, ?2)",
                params![name, now_ms()],
            )?;
            project_by_id(tx, tx.last_insert_rowid())
        })
    }

    /// 编辑（单事务）：`name` 变更 + 成员增删。added/removed 都携带调用方所见
    /// 的 session 行主键——事务内逐条核对（r3 §9-1：任何成员前置条件失败都回滚
    /// 整笔，包括已写成功的改名）。added 还要求会话当前不归属**其它**项目（防
    /// 弹窗打开期间被归组后抢走）；removed 要求当前确实归属本项目（0 行命中 =
    /// 来源已变，拒绝）。项目必须活跃。
    pub fn edit(
        &self,
        id: i64,
        name: Option<&str>,
        added: &[(String, i64)],
        removed: &[(String, i64)],
    ) -> Result<()> {
        self.db.transaction(|tx| {
            require_active_project(tx, id)?;
            if let Some(name) = name {
                let name = name.trim();
                if name.is_empty() {
                    return Err(StoreError::Other("项目名称不能为空".into()));
                }
                tx.execute(
                    "UPDATE project SET name = ?1, updated_at = ?2 \
                     WHERE id = ?3 AND deleted_at IS NULL",
                    params![name, now_ms(), id],
                )?;
            }
            for (chat_id, record_id) in added {
                insert_member_tx(tx, id, "desktop", chat_id, *record_id, false)?;
            }
            for (chat_id, record_id) in removed {
                // 行身份先核对再删：弹窗打开期间会话同键重建（新行）时拒绝——
                // 否则会把用户已在新归属下的会话误删出本项目。
                let actual: Option<i64> = tx
                    .query_row(
                        "SELECT id FROM session WHERE channel = 'desktop' AND chat_id = ?1",
                        params![chat_id],
                        |row| row.get(0),
                    )
                    .optional()?;
                if actual != Some(*record_id) {
                    return Err(StoreError::Other(SESSION_CHANGED.into()));
                }
                let n = tx.execute(
                    "DELETE FROM project_member \
                     WHERE project_id = ?1 AND channel = 'desktop' AND chat_id = ?2 AND record_id = ?3",
                    params![id, chat_id, record_id],
                )?;
                if n == 0 {
                    // 零行命中：会话已不在本项目（被并发移动/移出），调用方的
                    // 来源快照过期——回滚整笔，让 UI 刷新后重试。
                    return Err(StoreError::Other(SESSION_CHANGED.into()));
                }
            }
            Ok(())
        })
    }

    /// 置顶 / 取消置顶。项目必须活跃。
    pub fn pin(&self, id: i64, pinned: bool) -> Result<()> {
        self.db.transaction(|tx| {
            require_active_project(tx, id)?;
            let n = tx.execute(
                "UPDATE project SET pinned = ?1, updated_at = ?2 \
                 WHERE id = ?3 AND deleted_at IS NULL",
                params![pinned, now_ms(), id],
            )?;
            if n == 0 {
                return Err(StoreError::Other(PROJECT_GONE.into()));
            }
            Ok(())
        })
    }

    /// 软删（成员关系保留，恢复原样归队）。幂等。
    pub fn delete(&self, id: i64) -> Result<()> {
        self.db.transaction(|tx| {
            let n = tx.execute(
                "UPDATE project SET deleted_at = ?1, updated_at = ?1 \
                 WHERE id = ?2 AND deleted_at IS NULL",
                params![now_ms(), id],
            )?;
            if n == 0 {
                return Err(StoreError::Other(PROJECT_GONE.into()));
            }
            Ok(())
        })
    }

    /// 恢复软删项目（保留原 position 与 pinned）。
    pub fn restore(&self, id: i64) -> Result<()> {
        self.db.transaction(|tx| {
            let n = tx.execute(
                "UPDATE project SET deleted_at = NULL, updated_at = ?1 \
                 WHERE id = ?2 AND deleted_at IS NOT NULL",
                params![now_ms(), id],
            )?;
            if n == 0 {
                return Err(StoreError::Other("项目不存在（或未被删除）".into()));
            }
            Ok(())
        })
    }

    /// 条件移除（r9-1，弹窗补偿路径）：仅当会话仍归属 `project_id` 且行主键
    /// 匹配时删除。返回是否真的移除了——已移出/已迁移/从未写入都返回 `false`
    ///（调用方视为「移除意图已完成」，不报错）；会话行换代拒绝。这里故意不校验
    /// 项目活跃：软删项目的成员行同样要能被清理。
    pub fn remove_member_from(
        &self,
        project_id: i64,
        channel: &str,
        chat_id: &str,
        expected_record_id: i64,
    ) -> Result<bool> {
        self.db.transaction(|tx| {
            let actual: Option<i64> = tx
                .query_row(
                    "SELECT id FROM session WHERE channel = ?1 AND chat_id = ?2",
                    params![channel, chat_id],
                    |row| row.get(0),
                )
                .optional()?;
            // 会话已被删除（/clear 等成员随会话一并清理）：移除意图已完成，
            // 返回 false 而不是误报补偿失败（r10-P2-2）；查到不同主键（换代）
            // 仍拒绝——那不是同一行。
            if actual.is_none() {
                return Ok(false);
            }
            if actual != Some(expected_record_id) {
                return Err(StoreError::Other(SESSION_CHANGED.into()));
            }
            let n = tx.execute(
                "DELETE FROM project_member \
                 WHERE project_id = ?1 AND channel = ?2 AND chat_id = ?3 AND record_id = ?4",
                params![project_id, channel, chat_id, expected_record_id],
            )?;
            Ok(n > 0)
        })
    }

    /// 拖拽排序：按入参顺序写 `position = idx`（只写活跃项目）。
    pub fn reorder(&self, ids: &[i64]) -> Result<()> {
        self.db.transaction(|tx| {
            for (idx, id) in ids.iter().enumerate() {
                tx.execute(
                    "UPDATE project SET position = ?1 WHERE id = ?2 AND deleted_at IS NULL",
                    params![idx as i64, id],
                )?;
            }
            Ok(())
        })
    }

    /// 移动会话归属：`Some(pid)` = 放入项目，`None` = 移出所有项目。
    /// `expected_record_id` 是调用方所见行主键，`expected_source` 是调用方所见
    /// 当前归属（`None` = 未归属；r3 §9-1：拖拽/菜单基于旧快照时，事务内同时
    /// 核对行身份与来源归属，来源已变即拒绝而非误写）。目标项目必须活跃。
    pub fn set_member(
        &self,
        project_id: Option<i64>,
        channel: &str,
        chat_id: &str,
        expected_record_id: i64,
        expected_source: Option<i64>,
    ) -> Result<()> {
        self.db.transaction(|tx| {
            let actual: Option<i64> = tx
                .query_row(
                    "SELECT id FROM session WHERE channel = ?1 AND chat_id = ?2",
                    params![channel, chat_id],
                    |row| row.get(0),
                )
                .optional()?;
            if actual != Some(expected_record_id) {
                return Err(StoreError::Other(SESSION_CHANGED.into()));
            }
            let current: Option<i64> = tx
                .query_row(
                    "SELECT project_id FROM project_member WHERE channel = ?1 AND chat_id = ?2",
                    params![channel, chat_id],
                    |row| row.get(0),
                )
                .optional()?;
            if let Some(pid) = project_id {
                // 目标活跃校验在前（r2 P2-2）：拖拽期间目标软删时，同项目幂等
                // 分支也不得静默成功。
                require_active_project(tx, pid)?;
                if current == Some(pid)
                    && (expected_source.is_none() || expected_source == Some(pid))
                {
                    // 已在目标项目：幂等出队（r7-4a/r8-3/r9-P2-1：expected_source
                    // =null 的重复登记——保存窗口内扫描已提交、成员快照未跟上时，
                    // 再提交一次应当成功返回而不是来源误报。仅 None/同目标放行；
                    // expected_source=Some(other) 且 current==Some(pid) 的旧移动
                    // 请求仍走下面的核对拒绝）。
                    return Ok(());
                }
            }
            if current != expected_source {
                return Err(StoreError::Other(SESSION_CHANGED.into()));
            }
            if let Some(pid) = project_id {
                // 来源归属已核对（current == expected_source）：move 语义下
                // 迁出旧项目是本操作的目的，allow_migrate = true。
                insert_member_tx(tx, pid, channel, chat_id, expected_record_id, true)?;
            } else {
                tx.execute(
                    "DELETE FROM project_member WHERE channel = ?1 AND chat_id = ?2",
                    params![channel, chat_id],
                )?;
            }
            Ok(())
        })
    }
}

/// 要求项目存在且未软删（编辑/置顶/放入成员的前置条件）。
fn require_active_project(tx: &Connection, id: i64) -> Result<()> {
    let deleted_at: Option<Option<i64>> = tx
        .query_row(
            "SELECT deleted_at FROM project WHERE id = ?1",
            params![id],
            |row| row.get(0),
        )
        .optional()?;
    match deleted_at {
        // 行不存在或已软删都按「项目不存在或已删除」拒绝。
        None | Some(Some(_)) => Err(StoreError::Other(PROJECT_GONE.into())),
        Some(None) => Ok(()),
    }
}

/// 插入成员。`record_id` 在本事务内核对会话行身份（防编辑期间同键重建后把
/// 归属写到新行上）；会话不存在也拒绝——成员只对已落库会话存在。
/// `migrate_from_other = false`（编辑弹窗 added）要求会话当前**不归属其它项目**
/// （r3 §9-1：added 不得抢走弹窗打开期间被归组到别处的会话；已归属本项目 =
/// 幂等跳过）；`true`（set_member 的移动语义）迁出旧项目——来源归属已由调用方
/// 核对过。
fn insert_member_tx(
    tx: &Connection,
    project_id: i64,
    channel: &str,
    chat_id: &str,
    record_id: i64,
    migrate_from_other: bool,
) -> Result<()> {
    let actual: Option<i64> = tx
        .query_row(
            "SELECT id FROM session WHERE channel = ?1 AND chat_id = ?2",
            params![channel, chat_id],
            |row| row.get(0),
        )
        .optional()?;
    if actual != Some(record_id) {
        return Err(StoreError::Other(SESSION_CHANGED.into()));
    }
    let current: Option<i64> = tx
        .query_row(
            "SELECT project_id FROM project_member WHERE channel = ?1 AND chat_id = ?2",
            params![channel, chat_id],
            |row| row.get(0),
        )
        .optional()?;
    if current == Some(project_id) {
        return Ok(());
    }
    if current.is_some() && !migrate_from_other {
        return Err(StoreError::Other(SESSION_CHANGED.into()));
    }
    tx.execute(
        "DELETE FROM project_member WHERE channel = ?1 AND chat_id = ?2",
        params![channel, chat_id],
    )?;
    tx.execute(
        "INSERT INTO project_member(project_id, channel, chat_id, record_id, added_at) \
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![project_id, channel, chat_id, record_id, now_ms()],
    )?;
    Ok(())
}

fn project_by_id(tx: &Connection, id: i64) -> Result<Project> {
    tx.query_row(
        "SELECT id, name, position, pinned, deleted_at, created_at, updated_at \
         FROM project WHERE id = ?1",
        params![id],
        row_project,
    )
    .map_err(|_| StoreError::Other(PROJECT_GONE.into()))
}

fn row_project(row: &rusqlite::Row<'_>) -> std::result::Result<Project, rusqlite::Error> {
    Ok(Project {
        id: row.get(0)?,
        name: row.get(1)?,
        position: row.get(2)?,
        pinned: row.get::<_, i64>(3)? != 0,
        deleted_at: row.get(4)?,
        created_at: row.get(5)?,
        updated_at: row.get(6)?,
        members: Vec::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::SessionStore;
    use rclaw_core::{Message, Role};

    fn setup(dir: &std::path::Path) -> (SessionStore, ProjectStore) {
        let session = SessionStore::new(crate::fs::Layout::new(dir.join("agent")));
        let projects = ProjectStore::new(session.db().clone());
        (session, projects)
    }

    fn add_session(session: &SessionStore, chat_id: &str) -> i64 {
        session
            .append("desktop", chat_id, &Message::plain(Role::User, "hello"))
            .unwrap();
        session
            .session_row_id("desktop", chat_id)
            .unwrap()
            .expect("落库行")
    }

    #[test]
    fn create_prepends_and_list_orders_by_position() {
        let dir = tempfile::tempdir().unwrap();
        let (_s, p) = setup(dir.path());
        let a = p.create("甲").unwrap();
        let b = p.create("乙").unwrap();
        // 新项目前插：乙（后建）排最前。
        let listed = p.list(false).unwrap();
        assert_eq!(
            listed.iter().map(|x| x.id).collect::<Vec<_>>(),
            vec![b.id, a.id]
        );
        assert!(listed.iter().all(|x| x.deleted_at.is_none()));
    }

    #[test]
    fn edit_renames_and_members_in_one_transaction() {
        let dir = tempfile::tempdir().unwrap();
        let (s, p) = setup(dir.path());
        let project = p.create("旧名").unwrap();
        let row = add_session(&s, "chat-1");
        // 名称 + 成员一次提交。
        p.edit(project.id, Some("新名"), &[("chat-1".into(), row)], &[])
            .unwrap();
        let listed = p.list(false).unwrap();
        assert_eq!(listed[0].name, "新名");
        assert_eq!(
            listed[0].members,
            vec![ProjectMember {
                chat_id: "chat-1".into(),
                record_id: row
            }]
        );

        // record_id 换代（同键重建）拒绝增删。
        let row2 = add_session(&s, "chat-2");
        let err = p
            .edit(project.id, None, &[("chat-2".into(), row + 100)], &[])
            .unwrap_err();
        assert!(err.to_string().contains("已变化"), "{err}");
        let err = p
            .edit(project.id, None, &[], &[("chat-2".into(), row + 100)])
            .unwrap_err();
        assert!(err.to_string().contains("已变化"), "{err}");
        // 正确身份的**真实成员**移除成功（先置入再删，成员数真实变化）。
        p.set_member(Some(project.id), "desktop", "chat-2", row2, None)
            .unwrap();
        assert_eq!(p.list(false).unwrap()[0].members.len(), 2);
        p.edit(project.id, None, &[], &[("chat-2".into(), row2)])
            .unwrap();
        let listed = p.list(false).unwrap();
        assert_eq!(listed[0].members.len(), 1);
        assert_eq!(listed[0].members[0].chat_id, "chat-1");
    }

    /// r3 §9-1：编辑事务内任一成员前置条件失败 → 整笔回滚（改名不生效、
    /// 已写成功的第一项增员也不留）。removed 用【真实存在但从未入组】的会话，
    /// 让失败落在「删除零行」分支而不是行身份校验（r2 P2-7）。
    #[test]
    fn edit_rolls_back_on_member_precondition_failure() {
        let dir = tempfile::tempdir().unwrap();
        let (s, p) = setup(dir.path());
        let project = p.create("原名").unwrap();
        let row = add_session(&s, "chat-1");
        let row_stray = add_session(&s, "chat-2");
        // 改名成功 + 第一项增员成功 + 第二项 removed 零行命中（真实会话但
        // 从未属于本项目）→ 全回滚。
        let err = p
            .edit(
                project.id,
                Some("新名"),
                &[("chat-1".into(), row)],
                &[("chat-2".into(), row_stray)],
            )
            .unwrap_err();
        assert!(err.to_string().contains("已变化"), "{err}");
        let listed = p.list(false).unwrap();
        assert_eq!(listed[0].name, "原名", "改名应被回滚");
        assert!(listed[0].members.is_empty(), "增员应被回滚");
    }

    /// r3 §9-1：added 不得抢走已归属其它项目的会话；removed 对「已移到别处」
    /// 的成员零行命中拒绝。
    #[test]
    fn edit_member_preconditions_reject_stale_source() {
        let dir = tempfile::tempdir().unwrap();
        let (s, p) = setup(dir.path());
        let a = p.create("A").unwrap();
        let b = p.create("B").unwrap();
        let row = add_session(&s, "chat-1");
        p.set_member(Some(b.id), "desktop", "chat-1", row, None)
            .unwrap();
        // A 的编辑弹窗（打开期间会话被归到 B）想加 chat-1 → 拒绝。
        let err = p
            .edit(a.id, None, &[("chat-1".into(), row)], &[])
            .unwrap_err();
        assert!(err.to_string().contains("已变化"), "{err}");
        // A 的编辑以为 chat-1 还是自己的成员（陈旧快照）想移除 → 零行命中拒绝。
        let err = p
            .edit(a.id, None, &[], &[("chat-1".into(), row)])
            .unwrap_err();
        assert!(err.to_string().contains("已变化"), "{err}");
    }

    #[test]
    fn set_member_moves_between_projects_and_validates_identity() {
        let dir = tempfile::tempdir().unwrap();
        let (s, p) = setup(dir.path());
        let a = p.create("A").unwrap();
        let b = p.create("B").unwrap();
        let row = add_session(&s, "chat-1");
        p.set_member(Some(a.id), "desktop", "chat-1", row, None)
            .unwrap();
        // 列表按 position 排：B（后建，position 更小）在前。
        let listed = p.list(false).unwrap();
        assert_eq!(listed[0].name, "B");
        assert_eq!(listed[0].members.len(), 0, "B 无成员");
        assert_eq!(listed[1].members.len(), 1, "A 有成员");
        // 移到 B：单项目不变式（不再属于 A）；来源预期 = A（陈旧来源被拒）。
        p.set_member(Some(b.id), "desktop", "chat-1", row, Some(a.id))
            .unwrap();
        let listed = p.list(false).unwrap();
        assert_eq!(listed[0].members.len(), 1, "B 持有成员");
        assert_eq!(listed[1].members.len(), 0, "A 已无成员");
        // 来源预期失配（以为还在 A）拒绝。
        let err = p
            .set_member(Some(a.id), "desktop", "chat-1", row, Some(a.id))
            .unwrap_err();
        assert!(err.to_string().contains("已变化"), "{err}");
        // 行主键失配拒绝。
        let err = p
            .set_member(Some(a.id), "desktop", "chat-1", row + 5, Some(b.id))
            .unwrap_err();
        assert!(err.to_string().contains("已变化"), "{err}");
        // 移出全部（来源预期 = 当前 B）。
        p.set_member(None, "desktop", "chat-1", row, Some(b.id))
            .unwrap();
        assert!(p.list(false).unwrap().iter().all(|x| x.members.is_empty()));
    }

    #[test]
    fn set_member_rejects_soft_deleted_project() {
        let dir = tempfile::tempdir().unwrap();
        let (s, p) = setup(dir.path());
        let project = p.create("P").unwrap();
        let row = add_session(&s, "chat-1");
        p.delete(project.id).unwrap();
        let err = p
            .set_member(Some(project.id), "desktop", "chat-1", row, None)
            .unwrap_err();
        assert!(err.to_string().contains("已删除"), "{err}");
        let err = p.pin(project.id, true).unwrap_err();
        assert!(err.to_string().contains("已删除"), "{err}");
        let err = p.edit(project.id, Some("x"), &[], &[]).unwrap_err();
        assert!(err.to_string().contains("已删除"), "{err}");
    }

    #[test]
    fn soft_delete_keeps_members_and_restore_reassembles() {
        let dir = tempfile::tempdir().unwrap();
        let (s, p) = setup(dir.path());
        let project = p.create("P").unwrap();
        let row = add_session(&s, "chat-1");
        p.set_member(Some(project.id), "desktop", "chat-1", row, None)
            .unwrap();
        p.pin(project.id, true).unwrap();
        p.delete(project.id).unwrap();
        // 软删：list(false) 不含；list(true) 含且成员与置顶保留。
        assert!(p.list(false).unwrap().is_empty());
        let all = p.list(true).unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(
            all[0].members,
            vec![ProjectMember {
                chat_id: "chat-1".into(),
                record_id: row
            }]
        );
        assert!(all[0].pinned);
        // 恢复：原样归队。
        p.restore(project.id).unwrap();
        let listed = p.list(false).unwrap();
        assert_eq!(listed[0].members.len(), 1);
        assert!(listed[0].pinned);
        // 重复恢复报错。
        assert!(p.restore(project.id).is_err());
    }

    #[test]
    fn reorder_writes_positions_for_active_projects() {
        let dir = tempfile::tempdir().unwrap();
        let (_s, p) = setup(dir.path());
        let a = p.create("甲").unwrap();
        let b = p.create("乙").unwrap();
        let c = p.create("丙").unwrap();
        p.reorder(&[c.id, a.id, b.id]).unwrap();
        let listed = p.list(false).unwrap();
        assert_eq!(
            listed.iter().map(|x| x.id).collect::<Vec<_>>(),
            vec![c.id, a.id, b.id]
        );
        assert_eq!(
            listed.iter().map(|x| x.position).collect::<Vec<_>>(),
            vec![0, 1, 2]
        );
    }

    #[test]
    fn deleting_session_clears_membership_in_delete_tx() {
        let dir = tempfile::tempdir().unwrap();
        let (s, p) = setup(dir.path());
        let project = p.create("P").unwrap();
        let row = add_session(&s, "chat-1");
        p.set_member(Some(project.id), "desktop", "chat-1", row, None)
            .unwrap();
        // 逐条删除（delete_session_tx 同事务清理成员）。
        s.delete_session("desktop", "chat-1").unwrap();
        assert!(p.list(false).unwrap()[0].members.is_empty());
    }

    /// 条件移除（r9-1）：命中才删；已移出/迁移返回 false 不报错；换代拒绝。
    #[test]
    fn remove_member_from_is_conditional() {
        let dir = tempfile::tempdir().unwrap();
        let (s, p) = setup(dir.path());
        let project = p.create("P").unwrap();
        let row = add_session(&s, "chat-1");
        let row2 = add_session(&s, "chat-2");
        p.set_member(Some(project.id), "desktop", "chat-1", row, None)
            .unwrap();
        // 命中：真移除。
        assert!(p
            .remove_member_from(project.id, "desktop", "chat-1", row)
            .unwrap());
        assert!(p.list(false).unwrap()[0].members.is_empty());
        // 已不在本项目：false（调用方视为完成）。
        assert!(!p
            .remove_member_from(project.id, "desktop", "chat-1", row)
            .unwrap());
        // 行主键换代：拒绝。
        let err = p
            .remove_member_from(project.id, "desktop", "chat-2", row2 + 9)
            .unwrap_err();
        assert!(err.to_string().contains("已变化"), "{err}");
    }

    #[test]
    fn clear_all_sessions_clears_membership() {
        let dir = tempfile::tempdir().unwrap();
        let (s, p) = setup(dir.path());
        let project = p.create("P").unwrap();
        let row = add_session(&s, "chat-1");
        p.set_member(Some(project.id), "desktop", "chat-1", row, None)
            .unwrap();
        s.clear_all_sessions().unwrap();
        assert!(p.list(false).unwrap()[0].members.is_empty());
    }
}
