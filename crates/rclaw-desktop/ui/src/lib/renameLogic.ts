/** 会话改名 / 停止命令的纯判定逻辑（无 DOM/React 依赖，便于用 `node --test` 直接跑）。 */

/** 文本是否是「停止」命令：精确 `/cancel`（`/cancellation`、`/cancel now` 都不算）。 */
export function isCancelCommand(text: string): boolean {
  return text.trim() === "/cancel";
}

/**
 * 占位会话改名遇到「会话记录已变化」时，是否应带新行主键自动重试一次。
 *
 * - `recordId` 必须是提交时的占位身份（undefined）；
 * - `wasLocalPlaceholder` 是**编辑开始**时的快照（列表刷新的 `localChatIds` 不可靠）；
 * - 只对「同 chat_id 的记录在编辑期间被建出来」这一种冲突自动重试。
 */
export function shouldAutoRetryPlaceholderRename(
  recordId: number | undefined,
  error: string,
  wasLocalPlaceholder: boolean,
): boolean {
  return recordId === undefined && wasLocalPlaceholder && error.includes("会话记录已变化");
}

/** 上传回执是否仍属于当前这次上传（false = 已被 `/cancel` 或更新的上传取代，回执应丢弃）。 */
export function uploadReceiptStillApplies(
  generation: number,
  currentGeneration: number,
): boolean {
  return generation === currentGeneration;
}

/**
 * 编辑开始时更新「本地占位」快照：
 * - 新编辑（双击 / 菜单）：按当前是否本地占位重算；
 * - 同一逻辑编辑的 retry 重入：**沿用既有快照**（首条消息可能已建行、`localChatIds`
 *   被列表刷新清掉，重算会丢掉占位首建竞态的自动重试）。
 */
export function nextPlaceholderSnapshot(
  previous: boolean | undefined,
  isRetry: boolean,
  isLocalPlaceholderNow: boolean,
): boolean {
  if (isRetry) {
    // retry 是同一逻辑编辑的重入：只用既有快照。缺失说明记录已换代/重建过
    // （bumpChatEpoch 清过），无法证明原编辑基于本地占位 → 不自动重试。
    return previous ?? false;
  }
  return isLocalPlaceholderNow;
}

/** 会话菜单的身份：打开时的记录主键 + 记录代次（同键重建时主键变，删除后重现时代次变）。 */
export interface ChatMenuIdentity {
  recordId?: number;
  epoch: number;
}

/** 列表刷新后菜单是否仍有效：记录主键或记录代次任一变化 → 失效（旧确认/旧快照作废）。 */
export function menuIdentityStillValid(
  opened: ChatMenuIdentity,
  currentRecordId: number | undefined,
  currentEpoch: number,
): boolean {
  return opened.recordId === currentRecordId && opened.epoch === currentEpoch;
}

/** 改名请求入队时的占位快照：菜单打开时的快照优先；缺失（其它入口）才用点击时的实时值。 */
export function resolveRequestRenameWasLocal(
  menuWasLocal: boolean | undefined,
  currentLocal: boolean,
): boolean {
  return menuWasLocal ?? currentLocal;
}
