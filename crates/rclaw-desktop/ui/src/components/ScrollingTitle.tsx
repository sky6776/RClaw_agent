/**
 * 会话标题（可滚动）：长标题在宽度不够时不再只剩省略号。
 *
 * 方案：**仅溢出时**做 ping-pong 跑马灯（到尾部停一下、原路退回），不整条连续绕圈——
 * 标题很短时不产生任何动画；设置里可关闭（关闭后回到普通省略号）。
 * 触发策略：
 * - 会话列表：当前会话行常驻滚动，其它行只在 hover / 键盘聚焦时滚动（列表里几十行
 *   同时跑动画既吵又费电）；移开鼠标/失焦立即回到标题开头（不会停在半截）。
 * - 会话页标题：常驻滚动（它就是当前上下文）。
 * 用户随时可用 title 属性拿到完整标题（桌面悬停提示）。
 * 无障碍：系统开启「减少动态效果」时不滚动，退回省略号 + title 提示。
 */
import { useEffect, useRef, useState } from "react";

/** 系统「减少动态效果」偏好（WebView 83 无 matchMedia.addEventListener，用 addListener 兜底）。 */
function usePrefersReducedMotion(): boolean {
  const [reduced, setReduced] = useState(false);
  useEffect(() => {
    const query = typeof window.matchMedia === "function"
      ? window.matchMedia("(prefers-reduced-motion: reduce)")
      : null;
    if (!query) return;
    const update = () => setReduced(query.matches);
    update();
    if (typeof query.addEventListener === "function") {
      query.addEventListener("change", update);
      return () => query.removeEventListener("change", update);
    }
    // 旧实现（Chrome 83 仍可用）：addListener/removeListener。
    query.addListener(update);
    return () => query.removeListener(update);
  }, []);
  return reduced;
}

export default function ScrollingTitle({
  text,
  enabled,
  /** 是否常驻滚动；false = 仅 hover / focus 时滚动（列表非当前行）。 */
  active = true,
  engaged: externalEngaged = false,
  className = "",
  /** 滚动速度（px/s），默认 30；标题很长时总时长上限 24s。 */
  speed = 30,
}: {
  text: string;
  enabled: boolean;
  active?: boolean;
  /** 行按钮把「悬停/键盘聚焦」状态传进来（标题 span 不是焦点目标，收不到子/父的焦点事件）。 */
  engaged?: boolean;
  className?: string;
  speed?: number;
}) {
  const outerRef = useRef<HTMLSpanElement | null>(null);
  const measureRef = useRef<HTMLSpanElement | null>(null);
  const [shift, setShift] = useState(0);
  const [hovered, setHovered] = useState(false);
  const reducedMotion = usePrefersReducedMotion();

  useEffect(() => {
    const outer = outerRef.current;
    const measure = measureRef.current;
    if (!outer || !measure) return;
    const update = () => {
      // +1：亚像素取整会漏掉「只差半像素」的溢出，宁可不滚也不误滚。
      const overflow = measure.scrollWidth - outer.clientWidth;
      setShift((prev) => {
        const next = overflow > 2 ? overflow + 1 : 0;
        return prev === next ? prev : next;
      });
    };
    update();
    if (typeof ResizeObserver === "undefined") {
      // 无 ResizeObserver（极旧 WebView）：窗口尺寸之外，拖动桌面侧栏分隔条只改变容器
      // 宽度、不触发 window.resize；用低频重测兜住这类容器变宽/变窄。
      const timer = window.setInterval(update, 750);
      window.addEventListener("resize", update);
      return () => {
        window.clearInterval(timer);
        window.removeEventListener("resize", update);
      };
    }
    const observer = new ResizeObserver(update);
    observer.observe(outer);
    return () => observer.disconnect();
  }, [text, enabled]);

  const scrolling = enabled && !reducedMotion && shift > 0;
  // 非当前行只在交互时滚动；离开交互后直接换回省略号（从头显示），不会停在半截。
  const animating = scrolling && (active || hovered || externalEngaged);
  const duration = Math.min(24, Math.max(4, shift / Math.max(speed, 1)));

  return (
    <span
      ref={outerRef}
      title={text}
      onMouseEnter={() => setHovered(true)}
      onMouseLeave={() => setHovered(false)}
      className={`relative block overflow-hidden whitespace-nowrap ${className}`}
    >
      {/* 隐藏测量层：文本真实宽度（不受省略号/动画位移影响）。放在 absolute 里，
          不参与布局，也不改变父行高度。 */}
      <span
        ref={measureRef}
        aria-hidden="true"
        className="pointer-events-none invisible absolute left-0 top-0 whitespace-nowrap"
      >
        {text}
      </span>
      {animating ? (
        <span
          className="rclaw-title-marquee"
          style={{
            ["--rclaw-marquee-shift" as string]: `-${shift}px`,
            ["--rclaw-marquee-duration" as string]: `${duration.toFixed(2)}s`,
          }}
        >
          {text}
        </span>
      ) : (
        <span className="block truncate">{text}</span>
      )}
    </span>
  );
}
