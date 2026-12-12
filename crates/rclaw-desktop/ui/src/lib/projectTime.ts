/** 项目会话行的相对时间（docs/projects-sidebar-design.md §5.5）。
 *
 * 规则对齐 ZCode taskListItemPresentation：刚刚 / {n}分 / {n}小时 / {n}天，
 * 不显示日期。`now` 由调用方注入（分钟级时钟刷新用），测试同样靠它定边界。
 */
export function formatRelativeTime(ts: number, now: number = Date.now()): string {
  const diff = now - ts;
  const minutes = Math.floor(diff / 60000);
  if (minutes < 1) return "刚刚";
  if (minutes < 60) return `${minutes}分`;
  const hours = Math.floor(minutes / 60);
  if (hours < 24) return `${hours}小时`;
  const days = Math.floor(hours / 24);
  return `${days}天`;
}
