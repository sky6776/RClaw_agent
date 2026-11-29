import test from "node:test";
import assert from "node:assert/strict";

import {
  isCancelCommand,
  menuIdentityStillValid,
  nextPlaceholderSnapshot,
  resolveRequestRenameWasLocal,
  shouldAutoRetryPlaceholderRename,
  uploadReceiptStillApplies,
} from "./renameLogic.ts";

test("isCancelCommand 只认精确 /cancel", () => {
  assert.equal(isCancelCommand("/cancel"), true);
  assert.equal(isCancelCommand("  /cancel  "), true);
  assert.equal(isCancelCommand("/cancellation"), false);
  assert.equal(isCancelCommand("/cancel now"), false);
  assert.equal(isCancelCommand("please /cancel"), false);
  assert.equal(isCancelCommand(""), false);
});

test("占位改名自动重试条件", () => {
  const conflict = "重命名会话失败: 会话记录已变化，请刷新列表后再试";
  // 占位身份 + 编辑开始时是本地占位 + 记录已变化 → 重试一次。
  assert.equal(shouldAutoRetryPlaceholderRename(undefined, conflict, true), true);
  // 已落库会话的换代冲突：不能自动重试（会改到替代记录上）。
  assert.equal(shouldAutoRetryPlaceholderRename(42, conflict, true), false);
  // 编辑开始时不是本地占位（同步重建边界）。
  assert.equal(shouldAutoRetryPlaceholderRename(undefined, conflict, false), false);
  // 其它错误（网络等）不自动重试。
  assert.equal(
    shouldAutoRetryPlaceholderRename(undefined, "重命名会话失败: 数据库忙", true),
    false,
  );
});

test("上传回执代次判定", () => {
  assert.equal(uploadReceiptStillApplies(3, 3), true);
  // /cancel 或新一次上传推进代次：旧回执必须丢弃。
  assert.equal(uploadReceiptStillApplies(3, 4), false);
});

test("占位快照：新编辑重算，retry 重入沿用旧值", () => {
  // 新编辑：按当前状态重算（之前是占位、现在已落库 → false）。
  assert.equal(nextPlaceholderSnapshot(true, false, false), false);
  assert.equal(nextPlaceholderSnapshot(undefined, false, true), true);
  // retry 重入：首条消息已建行、localChatIds 被清掉也要保留 true。
  assert.equal(nextPlaceholderSnapshot(true, true, false), true);
  assert.equal(nextPlaceholderSnapshot(false, true, true), false);
  // retry 但快照已被 bumpChatEpoch 清掉：无法证明原编辑是本地占位 → 不自动重试。
  assert.equal(nextPlaceholderSnapshot(undefined, true, false), false);
  assert.equal(nextPlaceholderSnapshot(undefined, true, true), false);
});

test("上传代次序列：取消后立刻重选，旧回执全部作废", () => {
  // 第一次上传代次 1；/cancel 推进到 2；立刻重选推进到 3。
  assert.equal(uploadReceiptStillApplies(1, 3), false);
  assert.equal(uploadReceiptStillApplies(2, 3), false);
  assert.equal(uploadReceiptStillApplies(3, 3), true);
});

test("菜单打开时的快照优先于点击时的 localChatIds", () => {
  // 菜单打开：recordId=undefined 且 wasLocal=true；点击前首条消息建行、localChatIds 被清。
  // 调用方传的是菜单打开时的快照，因此新请求仍是 true（否则占位首建竞态的重试会丢）。
  assert.equal(nextPlaceholderSnapshot(undefined, false, true), true);
  assert.equal(nextPlaceholderSnapshot(undefined, false, false), false);
});

test("菜单失效：记录主键或记录代次任一变化都失效", () => {
  const opened = { recordId: 42, epoch: 3 };
  assert.equal(menuIdentityStillValid(opened, 42, 3), true);
  // 同键重建：主键变。
  assert.equal(menuIdentityStillValid(opened, 43, 3), false);
  // 删除后重现：主键可能相同但代次已推进。
  assert.equal(menuIdentityStillValid(opened, 42, 4), false);
  // 占位菜单打开后建行：主键 undefined → 42。
  assert.equal(menuIdentityStillValid({ recordId: undefined, epoch: 1 }, 42, 1), false);
});

test("请求入队的占位快照：菜单打开值优先于点击时实时值", () => {
  // 菜单打开时是占位、点击时 localChatIds 已被清掉：仍用菜单快照 true。
  assert.equal(resolveRequestRenameWasLocal(true, false), true);
  // 菜单打开时不是占位、点击时 localChatIds 又出现（重建）：以打开时为准。
  assert.equal(resolveRequestRenameWasLocal(false, true), false);
  // 非菜单入口（没有快照）：实时算。
  assert.equal(resolveRequestRenameWasLocal(undefined, true), true);
  assert.equal(resolveRequestRenameWasLocal(undefined, false), false);
});
