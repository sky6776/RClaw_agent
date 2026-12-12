import test from "node:test";
import assert from "node:assert/strict";

import { formatRelativeTime } from "./projectTime.ts";

const NOW = 1_700_000_000_000;

test("刚刚：< 1 分钟", () => {
  assert.equal(formatRelativeTime(NOW - 0, NOW), "刚刚");
  assert.equal(formatRelativeTime(NOW - 59_999, NOW), "刚刚");
});

test("N分：1–59 分钟", () => {
  assert.equal(formatRelativeTime(NOW - 60_000, NOW), "1分");
  assert.equal(formatRelativeTime(NOW - 5 * 60_000, NOW), "5分");
  assert.equal(formatRelativeTime(NOW - 59 * 60_000, NOW), "59分");
});

test("N小时：1–23 小时", () => {
  assert.equal(formatRelativeTime(NOW - 60 * 60_000, NOW), "1小时");
  assert.equal(formatRelativeTime(NOW - 5.5 * 3600_000, NOW), "5小时");
  assert.equal(formatRelativeTime(NOW - 23 * 3600_000, NOW), "23小时");
});

test("N天：≥ 24 小时", () => {
  assert.equal(formatRelativeTime(NOW - 24 * 3600_000, NOW), "1天");
  assert.equal(formatRelativeTime(NOW - 3 * 24 * 3600_000, NOW), "3天");
  assert.equal(formatRelativeTime(NOW - 30 * 24 * 3600_000, NOW), "30天");
});

test("未来时间戳（时钟偏差）按刚刚处理", () => {
  assert.equal(formatRelativeTime(NOW + 60_000, NOW), "刚刚");
});
