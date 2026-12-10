#!/usr/bin/env bash
# 生成 GitHub Release 的「本次主要改动」段落。
#
# 输入（环境变量）：
#   TAG                发布 tag（正式版 vX.Y.Z；nightly 为 nightly）
#   VERSION            产物版本（tag 去掉 v；nightly 为 nightly-日期-sha）
#   PREV_TAG           上一个版本 tag；空表示没有可比对的历史
#   SHA                本次发布的提交
#   GITHUB_REPOSITORY  owner/repo（用于提交与 compare 链接）
#
# 手写约定：release-notes/<TAG>.md 存在且非空时作为「本次主要改动」，
# 自动生成的完整变更收进 <details>；不存在时直接用自动生成的内容。
set -euo pipefail

TAG="${TAG:?TAG is required}"
SHA="${SHA:-HEAD}"
PREV_TAG="${PREV_TAG:-}"
REPO="${GITHUB_REPOSITORY:-}"

if [[ -n "$PREV_TAG" ]]; then
  RANGE_ARGS=("${PREV_TAG}..${SHA}")
else
  # 没有历史 tag：只列最近 50 条，避免把全仓提交灌进 Release 页。
  RANGE_ARGS=(-n 50 "$SHA")
fi

auto_file="$(mktemp)"
trap 'rm -f "$auto_file"' EXIT

# 分组：feat / fix / perf / other。过滤 release 提交与 merge 提交，
# 并去掉 conventional commit 的类型前缀（分组标题已经表达类型）。
git log --no-merges --format='%h%x09%H%x09%s' "${RANGE_ARGS[@]}" \
  | awk -F '\t' '
    $3 ~ /^release v[0-9]/ { next }
    {
      subject = $3
      group = "other"
      lower = tolower(subject)
      if (lower ~ /^feat(\([^)]*\))?!?: /) group = "feat"
      else if (lower ~ /^fix(\([^)]*\))?!?: /) group = "fix"
      else if (lower ~ /^perf(\([^)]*\))?!?: /) group = "perf"
      sub(/^(feat|fix|perf|refactor|docs|test|ci|chore|style|build)(\([^)]*\))?!?:[[:space:]]*/, "", subject)
      if (subject == "") subject = $3
      print group "\t" $1 "\t" $2 "\t" subject
    }' > "$auto_file" || true

emit_group() {
  local key="$1" title="$2"
  if ! awk -F '\t' -v k="$key" '$1 == k { found = 1 } END { exit found ? 0 : 1 }' "$auto_file"; then
    return
  fi
  echo "### $title"
  echo
  awk -F '\t' -v k="$key" -v repo="$REPO" '
    $1 == k {
      if (repo == "") printf "- %s（%s）\n", $4, $2
      else printf "- %s（[%s](https://github.com/%s/commit/%s)）\n", $4, $2, repo, $3
    }' "$auto_file"
  echo
}

has_auto=0
for key in feat fix perf other; do
  if awk -F '\t' -v k="$key" '$1 == k { found = 1 } END { exit found ? 0 : 1 }' "$auto_file"; then
    has_auto=1
    break
  fi
done

emit_groups() {
  emit_group feat "新功能"
  emit_group fix "修复"
  emit_group perf "性能"
  emit_group other "其他变更"
  if [[ "$has_auto" -eq 0 ]]; then
    echo "_没有可列出的提交。_"
    echo
  fi
}

curated="release-notes/${TAG}.md"
if [[ -s "$curated" ]]; then
  echo "## 本次主要改动"
  echo
  cat "$curated"
  echo
  if [[ "$has_auto" -eq 1 ]]; then
    echo "<details>"
    echo "<summary>完整变更（自动生成）</summary>"
    echo
    emit_groups
    echo "</details>"
    echo
  fi
else
  echo "## 本次主要改动（自动生成）"
  echo
  emit_groups
fi

if [[ -n "$PREV_TAG" && -n "$REPO" ]]; then
  echo "**完整差异**：[${PREV_TAG}...${TAG}](https://github.com/${REPO}/compare/${PREV_TAG}...${TAG})"
  echo
fi
