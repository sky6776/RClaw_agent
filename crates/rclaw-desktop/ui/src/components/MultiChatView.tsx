import { useEffect, useMemo, useRef, useState } from "react";
import {
  api,
  effortLabel,
  type MultiChatBrief,
  type MultiChatDto,
  type MultiPreviewDto,
  type WebModelDto,
  type WebVendorDto,
} from "../lib/api";
import { useBackClose } from "../lib/backNav";
import { isAndroidDevice } from "../lib/useIsMobile";
import { useWebLogin } from "../lib/useWebLogin";
import { AssistantMarkdown } from "./Markdown";

/**
 * 全屏「多模型对比」页（设计稿 §25 / §26）。
 *
 * - 自由添加免费网页模型（未登录也能加，卡片上引导登录）；
 * - 底部一次广播，全部参与者同时派发，各自独立线程；
 * - 每次发送/重试/总结都先取服务端外发预览票据（展示接收方、正文与历史范围）再确认；
 * - 卡片点开查看该模型线程并可调整模型/档位/搜索；全部结束后可选付费/free 模型 + 4 种模板总结；
 * - 已存对比会话可重新打开；有在途请求时离开需确认。
 */

type PreviewAction =
  | { type: "send"; text: string; draft: string; /** 单席发送的目标席（缺省=广播）。 */ participantId?: string }
  | { type: "retry"; participantId: string; roundId: string }
  | {
      type: "summary";
      summarizerModel: string;
      summarizerEffort: string | null;
      summarizerSearch: boolean;
      template: string;
      roundId: string;
    };

interface LiveChunk {
  text: string;
  reasoning: string;
}

const TERMINAL = ["done", "error", "cancelled", "needs_login", "interrupted"];

function timeLabel(ts: number): string {
  const date = new Date(ts * 1000);
  if (Number.isNaN(date.getTime())) return "";
  return `${date.getMonth() + 1}/${date.getDate()} ${String(date.getHours()).padStart(2, "0")}:${String(date.getMinutes()).padStart(2, "0")}`;
}

// ---------------------------------------------------------------------------
// 面板拖高（2026-12-09 问题 3）：「会话」/「＋模型」两个上盖板的底缘原本
// 是固定 max-h-% 的死线，用户无法调整上下分界。这里用 Pointer Events 实现
// 纵向拖拽（触摸与鼠标同路），高度偏好拖动**结束**才写 localStorage，双击
// 手柄清除自定义高度回到默认（max-h-% 自动高度）。
// ---------------------------------------------------------------------------

const MULTI_LIST_PANEL_H_KEY = "rclaw_multi_list_panel_h";
const MULTI_ADD_PANEL_H_KEY = "rclaw_multi_add_panel_h";
/** 面板高度夹取下限（px）。 */
const PANEL_H_MIN = 96;
/** 面板与对比页其余区域（顶栏/输入区/最小正文）之间的余量（px）：拖动时
 *  按对比页容器实时高度夹取，另一个面板开着时按它**当前**的渲染高度扣除
 *  （两个面板可同时打开，不能把正文区压成 0）。 */
const PANEL_H_RESERVED = 140;
/** 拖拽手柄占位（px，随开合面板数累加）。 */
const PANEL_HANDLE_H = 12;
/** 极端短视口下的绝对下限：预算连两个 96 都放不下时同步降低下限，
 *  保证两块面板 + 手柄 + 正文预留的总和不超过容器（codex r6 P2）。 */
const PANEL_H_FLOOR = 48;

/** 从 localStorage 读面板高度偏好：缺失/非法/低于下限回退 null（默认
 *  max-h-% 行为）。写侧只存夹取过的值。 */
function readStoredPanelHeight(key: string): number | null {
  const raw = Number.parseInt(localStorage.getItem(key) ?? "", 10);
  // 拖动下限是硬底 24（与 clampPanelHeight 同口径，codex r7/r8 P2）：
  // 读写同一有效范围，显示时再按视口夹取。
  if (!Number.isFinite(raw) || raw < 24) return null;
  return raw;
}

/** 面板拖高手柄：贴在面板底缘之下的一条窄带（视觉线仍是面板的 border-b）。
 *  Pointer Events + setPointerCapture：鼠标与触摸同路；touch-action:none 只
 *  施加在手柄上，不挡面板滚动。
 *
 *  多指/多手柄仲裁（codex r2 P2）：宿主持有 dragOwnerRef（当前拖拽的所有者
 *  记号）与 dragCleanupRef（中断恢复闭包）。onPointerDown 先抢所有权——同一
 *  时刻只有一个手柄、一个指针在拖；第二指/另一手柄的按下被忽略。收尾
 *  （pointerup / pointercancel / lostpointercapture / 宿主清理）共用同一份
 *  幂等 restore：只清理仍是自己所有权的槽位，不会把别的拖拽状态清掉。 */
function PanelResizeHandle({
  onDrag,
  onEnd,
  onReset,
  dragOwnerRef,
  dragCleanupRef,
}: {
  onDrag: (clientY: number) => void;
  onEnd: () => void;
  onReset: () => void;
  /** 宿主级所有权槽（同一时刻只允许一个手柄拖拽）。 */
  dragOwnerRef: React.MutableRefObject<object | null>;
  /** 宿主级中断恢复槽（面板关闭/卸载时统一恢复全局样式）。 */
  dragCleanupRef: React.MutableRefObject<(() => void) | null>;
}) {
  const owner = useRef({});
  const onPointerDown = (e: React.PointerEvent<HTMLDivElement>) => {
    // 同一时刻只接受一个指针（含另一手柄的拖拽）：已有所有者时忽略。
    if (dragOwnerRef.current !== null) return;
    e.preventDefault();
    const target = e.currentTarget;
    const pointerId = e.pointerId;
    try {
      target.setPointerCapture(pointerId);
    } catch {
      // 已释放的指针（自动化/快速连点）：放弃本次拖拽。
      return;
    }
    dragOwnerRef.current = owner.current;
    document.body.style.cursor = "row-resize";
    document.body.style.userSelect = "none";
    let finished = false;
    // 全部事件按发起指针 ID 过滤（codex r3 P2）：隐式指针捕获下，第二根
    // 手指的移动/抬起也会命中手柄，不过滤会抢改高度或提前结束第一根的拖拽。
    const move = (ev: PointerEvent) => {
      if (ev.pointerId !== pointerId) return;
      if (ev.clientY > 0) onDrag(ev.clientY);
    };
    // 幂等收尾：指针抬起/取消/失去捕获/宿主清理共用；解绑用**注册时的同一
    // 引用**（codex r3 P2：此前后两处引用不一致会残留监听器）。
    const teardown = () => {
      if (finished) return;
      finished = true;
      target.removeEventListener("pointermove", move);
      target.removeEventListener("pointerup", end);
      target.removeEventListener("pointercancel", end);
      target.removeEventListener("lostpointercapture", end);
      document.body.style.cursor = "";
      document.body.style.userSelect = "";
      if (dragOwnerRef.current === owner.current) {
        dragOwnerRef.current = null;
        dragCleanupRef.current = null;
      }
    };
    const end = (ev?: PointerEvent) => {
      if (ev && ev.pointerId !== pointerId) return;
      if (finished) return;
      teardown();
      onEnd();
    };
    dragCleanupRef.current = teardown;
    target.addEventListener("pointermove", move);
    target.addEventListener("pointerup", end);
    target.addEventListener("pointercancel", end);
    target.addEventListener("lostpointercapture", end);
  };
  return (
    <div
      onPointerDown={onPointerDown}
      onDoubleClick={onReset}
      title="拖动调整面板高度（双击恢复默认）"
      className="h-3 shrink-0 cursor-row-resize bg-transparent transition-colors hover:bg-indigo-400/30"
      style={{ touchAction: "none" }}
    />
  );
}

/** 厂商小 logo（r3-UI-D/E）：会话列表/详情头部区分对话归属；轮次未结束时闪烁。 */
function VendorBadge({
  vendor,
  pulse,
}: {
  vendor?: WebVendorDto;
  pulse?: boolean;
}) {
  if (!vendor) return null;
  return (
    <span
      title={vendor.label}
      className={`flex h-4 w-4 shrink-0 items-center justify-center rounded-full text-[9px] text-white ${
        pulse ? "animate-pulse" : ""
      }`}
      style={{ backgroundColor: vendor.color }}
    >
      {vendor.badge}
    </span>
  );
}

export default function MultiChatView({
  onClose,
  onError,
  initialChatId,
  navSeq,
  onSessionChanged,
  onActiveChatChanged,
  onRegisterDeletedNotifier,
  onRegisterCreateInvoker,
  onExternalDeleted,
  onAfterCreate,
  briefs,
  onBusyChanged,
  onNavigateIntent,
  onRegisterLeaveInvoker,
  getForegroundEpoch,
  suspendBack,
  blockPointer,
}: {
  onClose: () => void;
  onError?: (message: string) => void;
  /** 打开前由 App 选定的目标会话：挂载选中它（不自动新建/不回落旧会话）。 */
  initialChatId?: string | null;
  /** 导航序号：App 每次「打开指定会话」都 +1——同一目标重点击/被拒后重点击
   *  也要重新触发切换（桌面侧栏在视图打开时仍可见可点，codex r1 P1-3）。 */
  navSeq?: number;
  /** 会话集合变化（新建/删除/发送/轮次完成）后通知 App 刷新侧栏摘要。 */
  onSessionChanged?: () => void;
  /** 视图实际选中的会话变化（含 null）：App 删除侧栏行时用它判断是否关视图
   *（multiTarget 只是打开时的目标，页内可切走，codex r1 P1-4）。 */
  onActiveChatChanged?: (chatId: string | null) => void;
  /** 注册「App 侧栏删除外部会话」的通知器（codex r2 P2 App:412）：删除落库
   *  后把 id 交给本页的墓碑与列表清理路径——页内「会话」面板不再保留该行，
   *  迟到的初始列表也不会把它带回来。卸载时以 no-op 覆盖。 */
  onRegisterDeletedNotifier?: (notify: (id: string) => void) => void;
  /** 注册「在当前视图内新建」的调用器（codex r4 P2 App:401）：视图已打开时
   *  桌面侧栏的「多模型对比」按钮走本页自己的 createChat（自带离开守卫），
   *  App 不再凭空创建空会话。卸载时以 no-op 覆盖。 */
  onRegisterCreateInvoker?: (invoke: () => void) => void;
  /** 旧实例卸载后的删除回执（codex r5 P2 825）：经 App 转发给**当前**实例
   *  做墓碑/列表清理——否则重开的实例还保留已删会话的行与详情。 */
  onExternalDeleted?: (id: string) => void;
  /** 页内新建成功并选中新会话后回调（codex r6 P2 App:395）：App 借此收起
   *  抽屉——安卓在对比页打开时滑开抽屉再点侧栏入口，新会话不能切到抽屉
   *  底下。 */
  onAfterCreate?: () => void;
  /** 侧栏 briefs 摘要（2026-12-09 问题 1）：侧栏改名成功后 App 刷新 briefs，
   *  顶栏与页内「会话」面板优先显示它的标题——改名立即可见，不必推进详情
   *  代次（codex 评审）。 */
  briefs?: MultiChatBrief[];
  /** 在途请求上报（2026-12-09 问题 4）：App 的侧栏显式导航据此决定是否
   *  先确认再关页。发送/总结/轮次运行/预览签票任一在途即 true；gen 在每次
   *  「空闲→忙碌」上升沿 +1——异步回执（Bot revive/仅本机）用它区分「同一
   *  个轮次」与「结束后又开始了新轮次」（codex r3 P1），避免旧许可取消新轮。
   */
  onBusyChanged?: (busy: boolean, gen: number) => void;
  /** 页内显式导航意图（codex r3/r4 P2）：新建与切换在本页通过离开守卫后、
   *  发起 IPC 前同步上报——App 推进前景代次，较早的 revive/仅本机回执据此
   *  作废，不会在回执到达前把页面卸载掉；A→B→A 往返也能作废旧许可。 */
  onNavigateIntent?: () => void;
  /** 注册「离开本页」的异步调用器（codex r9 P1）：App 的侧栏显式导航在
   *  忙碌确认后调用它——等取消被后端接纳再关页导航；失败（false）时 App
   *  留在本页。卸载时回收为恒 true 的 no-op。 */
  onRegisterLeaveInvoker?: (invoke: () => Promise<boolean>) => void;
  /** App 的前景导航代次读取器（codex r12 P2）：页内切换/新建在等待取消
   *  回执后复核它是否仍等于意图时刻的值——等待期间用户点了侧栏（推进
   *  代次）时，先发起的页内导航让位给后点的跨页入口。 */
  getForegroundEpoch?: () => number;
  /** 被上层覆盖（设置/活动打开在其上）：暂停本页对这些事件的全局返回处理
   *  （codex r5 基线 P2）——安卓返回与桌面 Esc 应由最上层消费。 */
  suspendBack?: boolean;
  /** 上层遮罩与本报同层（安卓抽屉 scrim 也 z-40、本页后渲染盖住它）：
   *  暂停本页的指针命中，让点击落到遮罩上收起抽屉，而不是命中本页按钮
   *  （codex r7 基线 P1）。 */
  blockPointer?: boolean;
}) {
  const [chats, setChats] = useState<MultiChatDto[]>([]);
  const [chat, setChat] = useState<MultiChatDto | null>(null);
  const [vendors, setVendors] = useState<WebVendorDto[]>([]);
  const [paidSummaries, setPaidSummaries] = useState<
    Array<{ value: string; label: string }>
  >([]);
  const [listOpen, setListOpen] = useState(false);
  const [addOpen, setAddOpen] = useState(false);
  /** 添加面板选中的模型（r3-UI-C：加时即选档位/联网；加后的「编辑」保留可再调）。 */
  const [picked, setPicked] = useState<{ vendorId: string; model: WebModelDto } | null>(
    null,
  );
  const [addEffort, setAddEffort] = useState("");
  const [addSearch, setAddSearch] = useState(false);
  /** 草稿按会话隔离（R24-09）：切页/新建不会把 A 的正文带进 B。 */
  const [drafts, setDrafts] = useState<Record<string, string>>({});
  /** 添加面板实例代次（codex r8 P2）：每次打开 +1——迟到的添加回执只关闭
   *  发起它的那次面板，不关用户后来重开的面板。 */
  const addPanelSeqRef = useRef(0);
  /** 已确认删除的会话 ID（R25-10）：迟到的详情回执不得把它们加回列表/选中。 */
  const deletedIdsRef = useRef<Set<string>>(new Set());
  /** 当前目标会话详情加载失败（R25-12）：给出可重试的错误态。 */
  const [detailError, setDetailError] = useState<string | null>(null);
  const [sending, setSending] = useState(false);
  const [busy, setBusy] = useState(false);
  const [activeParticipant, setActiveParticipant] = useState<string | null>(null);
  const [summaryOpen, setSummaryOpen] = useState(false);
  const [summarizer, setSummarizer] = useState("paid");
  const [summarizerEffort, setSummarizerEffort] = useState("");
  const [summarizerSearch, setSummarizerSearch] = useState(false);
  const [template, setTemplate] = useState("standard");
  const [summarizing, setSummarizing] = useState(false);
  const [summaryLive, setSummaryLive] = useState<string | null>(null);
  const [preview, setPreview] = useState<MultiPreviewDto | null>(null);
  const [previewAction, setPreviewAction] = useState<PreviewAction | null>(null);
  const [previewBusy, setPreviewBusy] = useState(false);
  const [live, setLive] = useState<Record<string, LiveChunk>>({});
  const [edit, setEdit] = useState<{
    model: string;
    effort: string;
    search: boolean;
    label: string;
  } | null>(null);
  /** 派发 IPC 在途（codex r11 P1 / r12 P1）：广播/重试的**受理回执到达之前**
   *  也必须按忙碌处理——否则同会话重选可能读回上一轮终态把 sending 清掉，
   *  用户在新轮详情到达前无确认离开，广播留在后台继续跑。绑定发起派发的
   *  会话：期间切到空闲的 B 时不得把 A 的在途标记算到 B 头上（否则离开 B
   *  会向空闲会话登记取消意图，误杀 B 的下一次正常派发）。 */
  const [dispatchPending, setDispatchPending] = useState<{ chatId: string } | null>(
    null,
  );
  /** 重试已被后端受理、但详情尚未确认它（codex r5 基线 P1）：重试分支
   *  不像发送那样 setSending，受理回执后 previewBusy 清零、旧详情仍显示
   *  终态——聚合 busy 会瞬间为假，侧栏切换就会无确认卸载页面并取消重试。
   *  这个标记在详情成功应用/离开确认取消/成功切页时清除，期间按忙碌处理。 */
  const [retrySettling, setRetrySettling] = useState(false);
  /** 重试受理的详情确认条件（codex r6 P1）：{roundId, minAttempts}——只有
   *  包含「本回合尝试数 ≥ 受理时+1」的快照才能清除 retrySettling。添加席位
   *  等旁路回执可能带回旧快照，不能让它提前清掉忙碌。 */
  const retrySettleRef = useRef<{ roundId: string; minAttempts: number } | null>(
    null,
  );
  /** 参与者卡片右键菜单（2026-12-09 问题 5）：「移除席位」直达，不必先开
   *  详情浮层。切会话/开预览时收起（effect），Esc 与安卓返回走 useBackClose。
   *  chatId 记录菜单所属会话（codex r2 P2）：detailReady 是渲染值，加载切换
   *  窗口里旧 DOM 的点击闭包仍可能通过——执行时改读实时 chatIdRef 核对。 */
  const [cardMenu, setCardMenu] = useState<{
    participantId: string;
    chatId: string;
    x: number;
    y: number;
  } | null>(null);

  const chatIdRef = useRef<string | null>(null);
  /** 视图实例存活标记（codex r3 P1 MultiChatView:759）：卸载后到达的异步
   *  选中回执（页内新建/删除兜底新建）不得再上报选中值或写状态——否则
   *  旧实例能把 App 的当前选中改成新会话，删除时误关真正打开的视图。 */
  const unmountedRef = useRef(false);
  /** 会话集合变化回调（ref 持有防过期闭包）：异步路径里调用最新版。 */
  const onSessionChangedRef = useRef(onSessionChanged);
  useEffect(() => {
    onSessionChangedRef.current = onSessionChanged;
  });
  /** 实际选中上报回调（ref 持有）：chatIdRef 每次变更点同步上报——App 的
   *  侧栏删除据此关视图，不等详情回执（codex r2 P1 App:409）。 */
  const onActiveChatChangedRef = useRef(onActiveChatChanged);
  /** 外部删除通知器注册回调（ref 持有，codex r2 P2 App:412）。 */
  const onRegisterDeletedNotifierRef = useRef(onRegisterDeletedNotifier);
  /** 「在当前视图内新建」注册回调（ref 持有，codex r4 P2 App:401）。 */
  const onRegisterCreateInvokerRef = useRef(onRegisterCreateInvoker);
  /** 旧实例删除回执的外发通道（ref 持有，codex r5 P2 825）。 */
  const onExternalDeletedRef = useRef(onExternalDeleted);
  /** 页内新建成功后的 App 回调（ref 持有，codex r6 P2 App:395）。 */
  const onAfterCreateRef = useRef(onAfterCreate);
  useEffect(() => {
    onActiveChatChangedRef.current = onActiveChatChanged;
  });
  useEffect(() => {
    onRegisterDeletedNotifierRef.current = onRegisterDeletedNotifier;
  });
  useEffect(() => {
    onRegisterCreateInvokerRef.current = onRegisterCreateInvoker;
  });
  useEffect(() => {
    onExternalDeletedRef.current = onExternalDeleted;
  });
  useEffect(() => {
    onAfterCreateRef.current = onAfterCreate;
  });
  /** 在途请求上报回调（ref 持有）：busy 计算变化时上报最新版（问题 4）。 */
  const onBusyChangedRef = useRef(onBusyChanged);
  useEffect(() => {
    onBusyChangedRef.current = onBusyChanged;
  });
  /** 页内新建的导航意图回调（ref 持有，codex r3 P2）。 */
  const onNavigateIntentRef = useRef(onNavigateIntent);
  useEffect(() => {
    onNavigateIntentRef.current = onNavigateIntent;
  });
  /** 异步离开调用器注册回调（ref 持有，codex r9 P1）。 */
  const onRegisterLeaveInvokerRef = useRef(onRegisterLeaveInvoker);
  useEffect(() => {
    onRegisterLeaveInvokerRef.current = onRegisterLeaveInvoker;
  });
  /** leaveCurrent 的渲染期镜像（ref 持有）：挂载时注册给 App 的调用器
   *  经它转发到最新闭包，读到的是当次真实的忙碌/状态。 */
  const leaveCurrentRef = useRef<
    (options?: { skipConfirm?: boolean }) => Promise<boolean>
  >(() => Promise.resolve(true));
  /** 侧栏改名的最新标题（问题 1）：briefs 由 App 持有并刷新，顶栏与页内
   *  「会话」面板优先显示 briefs 里的标题——App 刷新后改名立即可见，不必
   *  推进详情代次。briefs 缺该行/标题为空时回落详情或列表自己的标题。 */
  const briefTitle = (chatId: string, fallback?: string): string => {
    const title = briefs?.find((item) => item.id === chatId)?.title?.trim();
    if (title) return title;
    return fallback?.trim() || "多模型对比";
  };
  /** 对比页根容器（absolute inset-0）：拖高夹取用它的高度，避免把正文区
   *  与输入区压没（问题 3）。 */
  const rootRef = useRef<HTMLDivElement | null>(null);
  const listPanelRef = useRef<HTMLDivElement | null>(null);
  const addPanelRef = useRef<HTMLDivElement | null>(null);
  /** 面板拖高（问题 3）：null = 默认行为（max-h-% 自动高度）；拖过后为
   *  显式 px 高度（内联 style 覆盖 max-h）。偏好拖动结束时才写盘。ref 镜像
   *  供手柄的收尾回调读取当次最终值。 */
  const [listPanelH, setListPanelH] = useState<number | null>(() =>
    readStoredPanelHeight(MULTI_LIST_PANEL_H_KEY),
  );
  const [addPanelH, setAddPanelH] = useState<number | null>(() =>
    readStoredPanelHeight(MULTI_ADD_PANEL_H_KEY),
  );
  const listPanelHRef = useRef<number | null>(listPanelH);
  listPanelHRef.current = listPanelH;
  const addPanelHRef = useRef<number | null>(addPanelH);
  addPanelHRef.current = addPanelH;
  /** 拖拽仲裁与中断兜底（codex r1/r2 P2）：dragOwnerRef 是当前拖拽的所有者
   *  记号（同一时刻只允许一个手柄/指针），dragCleanupRef 是它的中断恢复闭包
   *  ——面板开合（被拖的那个可能随之卸载，收不到 pointerup）与视图卸载时
   *  统一恢复全局光标/禁选样式。 */
  const dragOwnerRef = useRef<object | null>(null);
  const dragCleanupRef = useRef<(() => void) | null>(null);
  useEffect(() => {
    return () => {
      dragCleanupRef.current?.();
      dragCleanupRef.current = null;
      dragOwnerRef.current = null;
    };
  }, [listOpen, addOpen]);
  /** 面板可用高度（codex r1 P2 / r2 P2 / r3 P2）：**偏好不动、显示取
   *  min(偏好, 可用)**——容器变矮（安卓旋转/软键盘）时收敛显示值、空间
   *  恢复自动回弹；localStorage 偏好与拖动值不受影响。两块面板同时有自定义
   *  高度时**在同一次计算里分配同一份预算**（按偏好比例，各保下限）——各自
   *  按对方上一帧高度夹取会在窗口恢复时双双重叠超预算。初始 Infinity 避免
   *  首帧误夹（effect 首跑即校正）。 */
  const [listPanelMaxH, setListPanelMaxH] = useState(Number.POSITIVE_INFINITY);
  const [addPanelMaxH, setAddPanelMaxH] = useState(Number.POSITIVE_INFINITY);
  useEffect(() => {
    const measure = () => {
      const total = rootRef.current?.clientHeight ?? 0;
      if (total <= 0) return;
      const handles =
        (listOpen ? PANEL_HANDLE_H : 0) + (addOpen ? PANEL_HANDLE_H : 0);
      // 预留量随容器收缩（codex r8 P2）：极短容器里固定 140px 会把预算
      // 压到下限以下，反过来溢出可用空间。
      const reserved = Math.min(PANEL_H_RESERVED, Math.floor(total / 3));
      const budget = Math.max(PANEL_H_FLOOR, total - reserved - handles);
      // 短视口动态下限（codex r6 P2）：预算不足两个 96 时按预算/2 收缩，
      // 保证面板+手柄+正文预留不超容器。
      // 短视口下限（codex r6/r7 P2）：预算不足两个 96 时按预算/2 收缩，
      // 极短视口（预算 < 96）允许降到硬底 24——面板+手柄+正文预留永不超容器。
      const min = Math.max(
        24,
        Math.min(PANEL_H_MIN, Math.floor(budget / 2)),
      );
      const listPref = listPanelH;
      const addPref = addPanelH;
      if (listOpen && addOpen && listPref != null && addPref != null) {
        // 双自定义高度：一次分配，两项之和不超过预算（codex r4 P2）：
        // 一侧偏好已在/低于下限 → 它按偏好原样显示，另一侧吃剩余；两侧都
        // 高于下限 → 按偏好比例缩放，份额不足下限的一侧改以下限保底、
        // 另一侧取剩余（预算 ≥ 2×下限时总和恰为预算）。
        const sum = listPref + addPref;
        if (sum <= budget) {
          setListPanelMaxH(Number.POSITIVE_INFINITY);
          setAddPanelMaxH(Number.POSITIVE_INFINITY);
        } else if (listPref <= min) {
          setListPanelMaxH(listPref);
          setAddPanelMaxH(Math.max(min, budget - listPref));
        } else if (addPref <= min) {
          setAddPanelMaxH(addPref);
          setListPanelMaxH(Math.max(min, budget - addPref));
        } else {
          const listShare = Math.floor((budget * listPref) / sum);
          if (listShare < min) {
            setListPanelMaxH(min);
            setAddPanelMaxH(Math.max(min, budget - min));
          } else if (budget - listShare < min) {
            setAddPanelMaxH(min);
            setListPanelMaxH(Math.max(min, budget - min));
          } else {
            setListPanelMaxH(listShare);
            setAddPanelMaxH(budget - listShare);
          }
        }
        return;
      }
      if (listOpen && addOpen && listPref != null && addPref == null) {
        // 混合（自定义 + 自动，codex r5 P2）：自动侧的自然高度先扣，自定义
        // 侧再扣回给自动侧留出下限——两侧上限同吃一份预算，不再只夹一侧。
        // 用 scrollHeight（自然内容高度）而非被夹取后的 offsetHeight（codex
        // r8 P2）：否则「夹取→变高→判定充足→解除上限」会反复伸缩。
        const addEl = addPanelRef.current;
        const addNatural = addEl
          ? Math.min(addEl.scrollHeight, Math.floor(total * 0.45))
          : 0;
        if (listPref + addNatural <= budget) {
          setListPanelMaxH(Number.POSITIVE_INFINITY);
          setAddPanelMaxH(Number.POSITIVE_INFINITY);
        } else {
          const listMax = Math.max(min, budget - addNatural);
          setListPanelMaxH(listMax);
          setAddPanelMaxH(
            Math.max(min, budget - Math.min(listPref, listMax)),
          );
        }
        return;
      }
      if (listOpen && addOpen && listPref == null && addPref != null) {
        // 自然高度同上（codex r8 P2）。
        const listEl = listPanelRef.current;
        const listNatural = listEl
          ? Math.min(listEl.scrollHeight, Math.floor(total * 0.40))
          : 0;
        if (addPref + listNatural <= budget) {
          setListPanelMaxH(Number.POSITIVE_INFINITY);
          setAddPanelMaxH(Number.POSITIVE_INFINITY);
        } else {
          const addMax = Math.max(min, budget - listNatural);
          setAddPanelMaxH(addMax);
          setListPanelMaxH(
            Math.max(min, budget - Math.min(addPref, addMax)),
          );
        }
        return;
      }
      if (listOpen && addOpen) {
        // 双自动（codex r7/r8 P2）：五五分同一份预算，且不越过类上的
        // 百分比上限（内联 maxHeight 会盖过 40%/45% 类，必须取较小值）。
        const half = Math.floor(budget / 2);
        setListPanelMaxH(Math.min(half, Math.floor(total * 0.40)));
        setAddPanelMaxH(
          Math.min(budget - half, Math.floor(total * 0.45)),
        );
      } else {
        // 单开（codex r9/r10 P2）：自定义高度按整份预算（拖动结果不被类
        // 百分比上限反压）；**自动**面板才受类上的 40% / 45% 约束。
        setListPanelMaxH(
          listPanelH != null
            ? budget
            : listOpen
              ? Math.min(budget, Math.floor(total * 0.40))
              : Number.POSITIVE_INFINITY,
        );
        setAddPanelMaxH(
          addPanelH != null
            ? budget
            : addOpen
              ? Math.min(budget, Math.floor(total * 0.45))
              : Number.POSITIVE_INFINITY,
        );
      }
    };
    measure();
    window.addEventListener("resize", measure);
    // 自动高度面板内容变化（如厂商列表回执后变高）不触发 window resize
    // （codex r4 P2）：观察根容器与两个面板，尺寸变化即重算预算。测量的
    // 输出对相同输入幂等，观察自身高度的变化不会形成回路。
    let observer: ResizeObserver | null = null;
    if (typeof ResizeObserver !== "undefined") {
      observer = new ResizeObserver(() => measure());
      for (const el of [rootRef.current, listPanelRef.current, addPanelRef.current]) {
        if (el) observer.observe(el);
      }
    }
    return () => {
      window.removeEventListener("resize", measure);
      observer?.disconnect();
    };
    // 受限面板的内容变化不改变外框（RO 不触发，codex r9 P2）：把影响
    // scrollHeight 的状态并入依赖，内容一变就重算预算。
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [
    listOpen,
    addOpen,
    listPanelH,
    addPanelH,
    picked,
    vendors,
    chats.length,
    chat?.id,
    chat?.participants.length,
    chat?.rounds.length,
  ]);
  /** 拖动中的夹取：期望高度 = clientY - 面板顶缘；上限 = 容器高 - 预留 -
   *  另一面板（若开着）当前渲染高度。返回 null = 拿不到参照（放弃本次）。 */
  const clampPanelHeight = (me: "list" | "add", clientY: number): number | null => {
    const panel = me === "list" ? listPanelRef.current : addPanelRef.current;
    if (!panel) return null;
    const top = panel.getBoundingClientRect().top;
    const total = rootRef.current?.clientHeight ?? window.innerHeight;
    const handles =
      (listOpen ? PANEL_HANDLE_H : 0) + (addOpen ? PANEL_HANDLE_H : 0);
    // 与 measure 同口径的收缩预留（codex r9 P2）：短视口下拖动可达的
    // 高度必须等于自动显示允许的高度。
    const reserved = Math.min(PANEL_H_RESERVED, Math.floor(total / 3));
    const budget = Math.max(PANEL_H_FLOOR, total - reserved - handles);
    // 短视口下限同上（codex r6/r7 P2）：硬底 24，且不超过预算的一半。
    const min = Math.max(
      24,
      Math.min(PANEL_H_MIN, Math.floor(budget / 2)),
    );
    const otherOpen = me === "list" ? addOpen : listOpen;
    const otherRect = me === "list" ? addPanelRef.current : listPanelRef.current;
    const otherH = otherOpen ? otherRect?.offsetHeight ?? 0 : 0;
    const max = Math.max(min, budget - otherH);
    return Math.max(min, Math.min(max, clientY - top));
  };
  /** 已处理的导航请求（seq,id）：同 seq 同 id 不重复触发（挂载时不重复选中）。 */
  const handledNavRef = useRef<{ seq: number; id: string | null }>({
    seq: navSeq ?? 0,
    id: initialChatId ?? null,
  });
  /** 席位详情/编辑实例代次：每次打开席位详情 +1——保存/移除回据它判定
   *  「还是同一个编辑实例」，期间切到别的席位不受迟到的旧回执影响
   *（codex r2 P1 MultiChatView:1126）。 */
  const editSeqRef = useRef(0);
  /** 名单待刷新标记（codex r5 P2 1766）：移除席位的刷新可能被随后开始的
   *  发送/重试淘汰（提交失败分支不补读详情）——置位后由下一次成功应用的
   *  详情清除；提交失败分支据此补刷，已移除席位不再留在页面。 */
  const rosterDirtyRef = useRef(false);
  /** 预览「签票→待确认」阶段的同步持有者（codex r2 P2 MultiChatView:881）：
   *  {chatId, epoch}。同一会话同一代次内，从签票在途到预览关闭/确认收尾
   *  全程只允许一个持有者（连按 Enter 不会多签票据）；持有在签票成功后
   *  **不**随 finally 释放，而是延续到 dismissPreview/确认收尾——消除
   *  「状态提交前 finally 已清锁」的空窗。切走会话（epoch/chat 变化）后旧
   *  持有者不再拦截新页面的签票，其迟到回执由既有身份检查丢弃。 */
  const previewHoldRef = useRef<{ chatId: string; epoch: number } | null>(null);
  const previewHoldActive = () => {
    const hold = previewHoldRef.current;
    return (
      !!hold &&
      hold.chatId === chatIdRef.current &&
      hold.epoch === viewEpochRef.current
    );
  };
  /** 关闭预览：票据、动作与持有者一并清（持有者只能由关闭/收尾释放）。 */
  const dismissPreview = () => {
    previewHoldRef.current = null;
    setPreview(null);
    setPreviewAction(null);
  };
  /** 渲染期同步镜像：删除/自动新建按 ID 对最新列表做函数式更新（R24-10）。 */
  const chatsRef = useRef<MultiChatDto[]>([]);
  chatsRef.current = chats;
  const roundRef = useRef<string | null>(null);
  /** 本次派发的运行身份：完成事件按 run_id 精确归因（B03）。 */
  const runRef = useRef<string | null>(null);
  // B03：签发请求到回执到达之间，done 事件先暂存；回执确立 run/round 身份后
  // 只重放匹配项。awaiting=false 期间的 done 仍走原有过滤。
  // 暂存的 done 事件带**会话身份**（R19-13）：切页/换会话后的迟到回执不得命中。
  const pendingDoneRef = useRef<
    { chatId: string; runId?: string; roundId: string }[]
  >([]);
  const awaitingReceiptRef = useRef(false);
  /// 正在加载的目标会话详情（R23-11/R24-08）：由目标会话与最新请求序号持有；
  /// 更新的一次 refresh/新建应用详情时结清，旧请求无权清掉新会话的加载态。
  const loadingChatRef = useRef<{ chatId: string; seq: number } | null>(null);
  /** 会话视图代次：切换/提交/重试时推进，使此前发出的详情请求全部失效。 */
  const viewEpochRef = useRef(0);
  /** 最近一次详情请求序号：只应用最新的一次响应。 */
  const requestSeqRef = useRef(0);
  const summarizingRef = useRef(false);
  /** 本轮正在流式的 attempt（重试旧轮也能收到增量）。 */
  const activeAttemptsRef = useRef<Set<string>>(new Set());
  /** 当前会话已知的全部 attempt id：迟到/他聊事件在入口就丢弃。 */
  const attemptIdsRef = useRef<Set<string>>(new Set());
  /** 尝试身份登记前到达的增量（刷新取得详情后再回放）。 */
  const earlyDeltasRef = useRef<
    Record<string, { text: string; reasoning: string }>
  >({});
  /** 当前总结的 summary_id（增量按它路由）。 */
  const summaryStreamIdRef = useRef<string>("");
  const login = useWebLogin(() => {
    void refresh();
    void api.webVendors().then(setVendors).catch(() => undefined);
  });

  useEffect(() => {
    summarizingRef.current = summarizing;
  }, [summarizing]);

  const rememberAttempts = (detail: MultiChatDto) => {
    const ids = new Set<string>();
    for (const round of detail.rounds) {
      for (const attempt of round.attempts) {
        ids.add(attempt.id);
        if (attempt.state === "running" || attempt.state === "queued") {
          activeAttemptsRef.current.add(attempt.id);
        }
      }
    }
    attemptIdsRef.current = ids;
  };

  const applyChat = (detail: MultiChatDto) => {
    // 已确认删除的会话（R25-10）：迟到详情不得重新加入列表或占回页面。
    if (deletedIdsRef.current.has(detail.id)) return;
    if (chatIdRef.current !== detail.id) return;
    // 详情成功应用 = 名单已是最新（codex r5 P2 1766）。
    rosterDirtyRef.current = false;
    // 详情已确认才解除「重试受理待确认」（codex r6 P1）：只有包含本次重试
    // 尝试（该回合尝试数 ≥ 受理前+1）的快照才算数——添加席位等旁路回执
    // 带回的旧快照不得提前清掉忙碌。
    const settleGate = retrySettleRef.current;
    if (
      !settleGate ||
      detail.rounds.some(
        (round) =>
          round.id === settleGate.roundId &&
          round.attempts.length >= settleGate.minAttempts,
      )
    ) {
      retrySettleRef.current = null;
      setRetrySettling(false);
    }
    rememberAttempts(detail);
    // 回放身份登记前到达的增量；最新轮全终态时校正发送按钮。
    const buffered = earlyDeltasRef.current;
    if (Object.keys(buffered).length > 0) {
      const replay: Record<string, { text: string; reasoning: string }> = {};
      for (const [attemptId, chunk] of Object.entries(buffered)) {
        if (attemptIdsRef.current.has(attemptId)) {
          replay[attemptId] = chunk;
          // 只移除已回放的缓存项；未登记（属于后续尝试）继续保留。
          delete earlyDeltasRef.current[attemptId];
        }
      }
      if (Object.keys(replay).length > 0) {
        setLive((current) => {
          const next = { ...current };
          for (const [attemptId, chunk] of Object.entries(replay)) {
            const entry = next[attemptId] ?? { text: "", reasoning: "" };
            next[attemptId] = {
              text: entry.text + chunk.text,
              reasoning: entry.reasoning + chunk.reasoning,
            };
          }
          return next;
        });
      }
    }
    // 只按「当前已提交轮」的持久终态校正发送按钮（旧详情不提前解锁）。
    // 等待受理回执期间同样不校正（codex r12 P2）：roundRef 还是上一轮，
    // 同会话重选带回的旧快照不得把新派发的发送态清掉。
    const lastRound = detail.rounds[detail.rounds.length - 1];
    if (
      !awaitingReceiptRef.current &&
      lastRound &&
      lastRound.id === roundRef.current &&
      lastRound.attempts.length > 0 &&
      lastRound.attempts.every((attempt) => TERMINAL.includes(attempt.state))
    ) {
      setSending(false);
    }
    setChat(detail);
    setChats((list) => {
      const index = list.findIndex((item) => item.id === detail.id);
      if (index < 0) return [detail, ...list];
      const next = [...list];
      next[index] = detail;
      return next;
    });
  };

  const refresh = async (id?: string) => {
    const target = id || chatIdRef.current;
    if (!target || deletedIdsRef.current.has(target)) return;
    const epoch = viewEpochRef.current;
    const seq = ++requestSeqRef.current;
    // 最新 refresh 接管同一目标会话的加载标记（R25-12）：它失败时由错误态
    // 给出重试，旧 select 的回执无权清理这个状态。
    if (loadingChatRef.current?.chatId === target) {
      loadingChatRef.current = { chatId: target, seq };
    }
    try {
      const detail = await api.multiChatGet(target);
      // 只应用「同一会话实例 + 最新请求」的响应：旧详情不能回退轮次/解锁按钮。
      if (
        epoch !== viewEpochRef.current ||
        seq !== requestSeqRef.current ||
        chatIdRef.current !== target
      ) {
        return;
      }
      applyChat(detail);
      // 最新请求已经给出目标会话的详情：加载态就此结清（R24-08）。
      if (loadingChatRef.current?.chatId === target) {
        loadingChatRef.current = null;
      }
      if (chatIdRef.current === target) setDetailError(null);
    } catch (error) {
      // 最新请求失败（R25-12）：为目标会话显示可重试错误态；过期请求不改写。
      if (
        epoch === viewEpochRef.current &&
        seq === requestSeqRef.current &&
        chatIdRef.current === target
      ) {
        setDetailError(String(error));
        if (loadingChatRef.current?.seq === seq) loadingChatRef.current = null;
      }
      onError?.(String(error));
    }
  };

  /** 页内选择的导航代次（codex r9 P2）：等待取消回执期间用户重新选择时，
   *  旧的切换不得在回执到达后继续生效。 */
  const selectSeqRef = useRef(0);
  const selectChat = async (id: string, options?: { skipLeave?: boolean }) => {
    if (deletedIdsRef.current.has(id)) return;
    if (id === chatIdRef.current) {
      // 同会话重选只刷新详情（R21-10）：推进代次会把在途 send/retry 回执变成
      // 过期，done 永久压在暂存里、按钮停在发送中。
      selectSeqRef.current += 1;
      // 但它是**用户的显式导航意图**（codex r10 P2）：推进 App 前景代次，
      // 使正在等待同一取消回执的跨页导航/在途新建回执作废。
      onNavigateIntentRef.current?.();
      setListOpen(false);
      await refresh(id);
      return;
    }
    const selectSeq = ++selectSeqRef.current;
    // 意图先于等待登记（codex r11 P2）：与 App 的跨页导航共用取消回执时，
    // 各自的最新导航才能胜出（先点的群聊不得抢先关页）。
    if (!options?.skipLeave) onNavigateIntentRef.current?.();
    // 与 App 跨页入口共用前景代次（codex r12 P2）：等待取消回执期间用户
    // 又点了侧栏群聊/会话（推进前景代次），先发起的页内切换不得后来居上。
    const fgAtIntent = getForegroundEpoch?.() ?? null;
    // 删除当前会话后的接替选择不再询问（R25-10）：删除本身已确认并取消在途。
    if (!options?.skipLeave && !(await leaveCurrent())) return;
    // 等待取消回执期间用户又选了别的会话：本次切换作废（codex r9 P2）。
    if (selectSeqRef.current !== selectSeq) return;
    if (fgAtIntent !== null && (getForegroundEpoch?.() ?? null) !== fgAtIntent) {
      return;
    }
    // 等待期间目标被删（外部删除通知/菜单删除）或视图已卸载：不得选中
    // 一个打不开的会话（codex r10 P2）。
    if (deletedIdsRef.current.has(id) || unmountedRef.current) return;
    // 确认后成功切走：旧会话的重试受理标记不再属于本页。
    retrySettleRef.current = null;
    setRetrySettling(false);
    const changed = true;
    viewEpochRef.current += 1;
    requestSeqRef.current += 1;
    chatIdRef.current = id;
    // 选中同步上报（codex r2 P1 App:409）：不等详情回执，App 的侧栏删除
    // 判据立刻跟上实际选中。
    onActiveChatChangedRef.current?.(id);
    setActiveParticipant(null);
    setEdit(null);
    setListOpen(false);
    setLive({});
    setSummaryLive(null);
    if (changed) {
      // 旧页面触发的登录窗口不跨会话保留。
      void login.cancel();
      // 旧会话的运行态/流式身份不带到新会话：按钮不能停在发送中。
      setSending(false);
      setSummarizing(false);
      summarizingRef.current = false;
      activeAttemptsRef.current.clear();
      attemptIdsRef.current = new Set();
      summaryStreamIdRef.current = "";
      // 等待位、暂存回执与预览/忙碌态同样属于旧页面（R19-13/R22-09）。
      awaitingReceiptRef.current = false;
      pendingDoneRef.current = [];
      dismissPreview();
      setPreviewBusy(false);
    }
    const epoch = viewEpochRef.current;
    const seq = ++requestSeqRef.current;
    loadingChatRef.current = { chatId: id, seq };
    setDetailError(null);
    try {
      const detail = await api.multiChatGet(id);
      // 旧详情不得写回更晚选择的页面（R20-10）：与 refresh 同身份检查。
      if (
        epoch !== viewEpochRef.current ||
        seq !== requestSeqRef.current ||
        chatIdRef.current !== id
      ) {
        return;
      }
      applyChat(detail);
      setDetailError(null);
    } catch (error) {
      // 仅当仍是当前目标时展示错误（R25-12）。
      if (epoch === viewEpochRef.current && seq === requestSeqRef.current) {
        setDetailError(String(error));
      }
      onError?.(String(error));
    } finally {
      // 只结清**本次**登记的加载态：更新的 refresh 已应用详情并清掉时不再重复；
      // 被更新请求接管的失败也不会把「新会话加载中」错误地解除。
      if (loadingChatRef.current?.seq === seq) {
        loadingChatRef.current = null;
      }
    }
  };

  useEffect(() => {
    let cancelled = false;
    // 挂载即**独立**发起三组请求（R28-10）：列表、厂商目录、付费总结模型各自
    // 成功各自写入、各自失败各自报错——单个请求失败不牵连其余（R27-09 的
    // 解耦再进一步：失败链路也不串联）。
    void (async () => {
      try {
        const vendorList = await api.webVendors();
        if (!cancelled) setVendors(vendorList);
      } catch (error) {
        if (!cancelled) onError?.(String(error));
      }
    })();
    void (async () => {
      try {
        const paidList = await api.multiChatSummaryModels();
        if (!cancelled) setPaidSummaries(paidList);
      } catch (error) {
        if (!cancelled) onError?.(String(error));
      }
    })();
    const mountEpoch = viewEpochRef.current;
    // StrictMode 效果重放（开发模式，codex r3 P1 MultiChatView:759）：上一轮
    // cleanup 已上报 null，重放时把**当前**选中的会话重新发布给 App（若有），
    // 并复位存活标记（cleanup 曾把它置 true）。
    unmountedRef.current = false;
    if (chatIdRef.current) onActiveChatChangedRef.current?.(chatIdRef.current);
    // 显式目标（codex r1 P1-6）：不等列表、不取「最新一条」快照——直接带
    // 会话身份加载详情（失败在页面给出该目标的可重试错误态，不回落别的
    // 会话，也不自动新建）。selectChat 自带墓碑检查。
    const initial = initialChatId ?? null;
    if (initial) {
      void selectChat(initial, { skipLeave: true });
    }
    (async () => {
      try {
        const list = await api.multiChatList();
        if (cancelled) return;
        // 迟到的初始化列表按墓碑过滤（R26-06），并以函数式更新合并：初始化
        // 期间的新建/删除不能被这份旧列表覆盖，也不能把已删会话写回来。
        const visible = list.filter((item) => !deletedIdsRef.current.has(item.id));
        setChats((current) => {
          // 冲突时保留页内已有条目（codex r2 P2 MultiChatView:399）：显式目标
          // 先加载、随后发送/加席已更新的同 ID 行，不被更旧的列表快照回退；
          // 列表只补缺项，合并后按 updated_ts 排序。
          const merged = new Map<string, MultiChatDto>();
          for (const item of current) {
            if (!deletedIdsRef.current.has(item.id)) merged.set(item.id, item);
          }
          for (const item of visible) {
            if (!merged.has(item.id)) merged.set(item.id, item);
          }
          return Array.from(merged.values()).sort(
            (a, b) => b.updated_ts - a.updated_ts,
          );
        });
        // 无显式目标才有「自动选最新/自动新建」的默认行为（codex r1 P1-6）。
        const canSelect =
          !cancelled &&
          chatIdRef.current === null &&
          viewEpochRef.current === mountEpoch;
        if (initial || !canSelect) return;
        const target = visible[0] ?? null;
        if (target && !deletedIdsRef.current.has(target.id)) {
          chatIdRef.current = target.id;
          onActiveChatChangedRef.current?.(target.id);
          rememberAttempts(target);
          setChat(target);
          return;
        }
        try {
          // 与主动新建共用在途 Promise（codex r5 P2 755 / r6 P2 902）。
          const created = await createChatOnce();
          if (!created) return;
          // 已落库：无论实例是否存活，先同步侧栏摘要（codex r4 P2 751）。
          onSessionChangedRef.current?.();
          // 创建期间视图可能已卸载：回执不再触碰任何状态（codex r2 P2
          // MultiChatView:422）；等待期间已选中别的会话/视图已换代：新会话
          // 只进列表，不夺页（R23-11）。
          if (cancelled) return;
          if (deletedIdsRef.current.has(created.id)) return;
          if (chatIdRef.current !== null || viewEpochRef.current !== mountEpoch) {
            setChats((current) =>
              current.some((item) => item.id === created.id)
                ? current
                : [created, ...current],
            );
            return;
          }
          chatIdRef.current = created.id;
          onActiveChatChangedRef.current?.(created.id);
          rememberAttempts(created);
          setChat(created);
          setChats((current) =>
            current.some((item) => item.id === created.id)
              ? current
              : [created, ...current],
          );
        } catch (error) {
          if (!cancelled) onError?.(String(error));
        }
      } catch (error) {
        if (!cancelled) onError?.(String(error));
      }
    })();
    // 外部删除通知器注册（codex r2 P2 App:412）：App 侧栏删除成功后把 id
    // 交给本页现有的墓碑/列表清理路径；卸载时回收为 no-op。
    onRegisterDeletedNotifierRef.current?.((id) => {
      deletedIdsRef.current.add(id);
      chatsRef.current = chatsRef.current.filter((item) => item.id !== id);
      setChats((list) => list.filter((item) => item.id !== id));
      // codex r6 P2 538：删的是**当前**会话（旧实例发起删除后重开本页）
      // → 走与页内删除同一套失效流程：撤在途、清选择与流式身份、接替
      // 选择（无接替时留空态，不自动新建）。墓碑已在上面落位。
      if (chatIdRef.current !== id) return;
      void api.multiChatCancel(id);
      // 当前会话被外部删除：重试受理标记随页面一起失效（codex r7 P2）——
      // 否则旧轮的确认条件会一直吊着，出现无谓的离开确认。
      retrySettleRef.current = null;
      setRetrySettling(false);
      viewEpochRef.current += 1;
      requestSeqRef.current += 1;
      chatIdRef.current = null;
      onActiveChatChangedRef.current?.(null);
      loadingChatRef.current = null;
      setChat(null);
      setSending(false);
      setSummarizing(false);
      summarizingRef.current = false;
      setLive({});
      setSummaryLive(null);
      activeAttemptsRef.current.clear();
      attemptIdsRef.current = new Set();
      summaryStreamIdRef.current = "";
      awaitingReceiptRef.current = false;
      pendingDoneRef.current = [];
      dismissPreview();
      setPreviewBusy(false);
      const rest = chatsRef.current;
      if (rest[0]) {
        void selectChat(rest[0].id, { skipLeave: true });
      }
    });
    // 「在当前视图内新建」注册（codex r4 P2 App:401 / r5 P2 525）：转发到
    // **最新**的 createChat——挂载时捕获的闭包读到的发送/总结/运行态守卫
    // 永远是初始值；卸载时回收为 no-op。
    onRegisterCreateInvokerRef.current?.(() => {
      void createChatRef.current();
    });
    // App 侧栏离开的异步取消失败保护（codex r9 P1）：等后端接纳取消再关页；
    // App 的 requestMultiNav 已确认过，这里跳过重复弹窗（codex r10 P2）。
    onRegisterLeaveInvokerRef.current?.(() =>
      leaveCurrentRef.current({ skipConfirm: true }),
    );
    return () => {
      cancelled = true;
      unmountedRef.current = true;
      const current = chatIdRef.current;
      // 仅忙碌时补发、且同一会话同一活动段只取消一次（codex r8/r9）：空闲
      // 关闭不调用（后端「无 run 的整会话取消」会登记短取消意图，误伤随后
      // 的正常发送）；换会话或开始了新活动后旧标记失效，照常补发。
      const dispatched = cancelDispatchedRef.current;
      const alreadyCancelled =
        !!dispatched &&
        dispatched.chatId === current &&
        dispatched.gen === busyGenRef.current;
      if (current && busyForNavRef.current && !alreadyCancelled) {
        void api.multiChatCancel(current);
      }
      onRegisterDeletedNotifierRef.current?.(() => undefined);
      onRegisterCreateInvokerRef.current?.(() => undefined);
      onRegisterLeaveInvokerRef.current?.(() => Promise.resolve(true));
      // 卸载即上报失选（codex r2 P1 App:409）：App 侧不再保留旧实例的选中值。
      onActiveChatChangedRef.current?.(null);
      // 在途上报复位（问题 4）：App 不得残留旧实例的 busy（gen 保留，旧
      // 许可本就随实例卸载作废——App 侧另有 multiOpen 判定）。
      onBusyChangedRef.current?.(false, busyGenRef.current);
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  // 视图保持打开期间 App 的导航请求（navSeq 前进 / 目标变化）→ 响应式切换
  // 目标会话（codex r1 P1-3：同一目标重点击也要生效；挂载时 seq/id 已是初值，
  // 不会重复选中——挂载目标由挂载 effect 负责）。
  useEffect(() => {
    const seq = navSeq ?? 0;
    const id = initialChatId ?? null;
    const handled = handledNavRef.current;
    if (seq === handled.seq && id === handled.id) return;
    handledNavRef.current = { seq, id };
    // 同 id 也进入 selectChat：走其「同会话重选只刷新」分支——目标加载失败后
    // 重点击侧栏行可以重试（codex r2 P2 MultiChatView:467）。
    if (id) {
      void selectChat(id);
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [navSeq, initialChatId]);

  // 流式增量按 attempt_id + kind 分流；其它会话/旧轮次的事件直接丢弃。
  // StrictMode 重放（codex r5 P2 659）：cleanup 之后才返回的注册回执立即
  // 自行解绑——否则同一事件被订阅两次，侧栏摘要刷新/流式增量都会翻倍。
  useEffect(() => {
    const unlisten: Array<() => void> = [];
    let disposed = false;
    const track = (fn: () => void) => {
      if (disposed) fn();
      else unlisten.push(fn);
    };
    void api
      .onMultiChatDelta((payload) => {
        if (disposed) return;
        if (payload.chat_id !== chatIdRef.current) return;
        // 只接受当前会话已登记的 attempt（重试旧轮经 participant_state
        // 的 running 事件登记），其它一律丢弃。
        if (!activeAttemptsRef.current.has(payload.attempt_id)) {
          // 尝试身份尚未登记（事件先于详情）：先缓存增量，刷新后回放。
          const entry = earlyDeltasRef.current[payload.attempt_id] ?? {
            text: "",
            reasoning: "",
          };
          earlyDeltasRef.current[payload.attempt_id] =
            payload.kind === "reasoning"
              ? { ...entry, reasoning: entry.reasoning + payload.delta }
              : { ...entry, text: entry.text + payload.delta };
          void refresh();
          return;
        }
        setLive((current) => {
          const entry = current[payload.attempt_id] ?? { text: "", reasoning: "" };
          const next =
            payload.kind === "reasoning"
              ? { ...entry, reasoning: entry.reasoning + payload.delta }
              : { ...entry, text: entry.text + payload.delta };
          return { ...current, [payload.attempt_id]: next };
        });
      })
      .then((fn) => track(fn));
    void api
      .onMultiChatState((payload) => {
        if (disposed) return;
        if (payload.chat_id !== chatIdRef.current) return;
        if (!attemptIdsRef.current.has(payload.attempt_id)) {
          // 新尝试先到事件后到详情：刷新把它纳入身份集（不丢首包增量）。
          void refresh();
          return;
        }
        if (payload.status === "running") {
          activeAttemptsRef.current.add(payload.attempt_id);
        }
        if (TERMINAL.includes(payload.status)) {
          activeAttemptsRef.current.delete(payload.attempt_id);
          setLive((current) => {
            if (!(payload.attempt_id in current)) return current;
            const next = { ...current };
            delete next[payload.attempt_id];
            return next;
          });
        }
        void refresh();
      })
      .then((fn) => track(fn));
    void api
      .onMultiChatRoundDone((payload) => {
        if (disposed) return;
        if (payload.chat_id !== chatIdRef.current) return;
        // 轮次收尾：侧栏摘要同步刷新（updated_ts 在入轮时已更新；这里兜底
        // 迟到完成对摘要排序/计数的影响——codex r1 P2-1 的口径修正）。
        onSessionChangedRef.current?.();
        // 只收当前轮的收尾：旧轮/旧会话迟到事件不能提前解锁发送。
        // roundRef 尚未更新（轮次极快完成）时以详情校正为准。
        // 有 run 身份时只认它：同一 round 的旧 run 迟到 done 不得解锁新操作。
        const runId = (payload as { run_id?: string }).run_id;
        // B03：回执未到达（run/round 身份未确立）时先暂存，避免旧 run 的 done
        // 抢先解锁、也避免新 run 的 done 因身份未定而被丢弃。
        if (awaitingReceiptRef.current) {
          pendingDoneRef.current.push({
            chatId: payload.chat_id,
            runId,
            roundId: payload.round_id,
          });
          return;
        }
        if (runId && runRef.current && runId !== runRef.current) {
          void refresh();
          return;
        }
        if (payload.round_id !== roundRef.current && roundRef.current) {
          void refresh();
          return;
        }
        // 匹配的终态回执即该回合新尝试完成的证据（codex r13 dsh P2）：受理
        // 门同步结算——详情刷新失败时页面也不会一直按忙碌。
        const settleGate = retrySettleRef.current;
        // run 缺失时按 round 兜底（codex r13 dsh P2）：与暂存回放的匹配
        // 口径一致（item.runId === run || !item.runId）。
        if (
          settleGate &&
          payload.round_id === settleGate.roundId &&
          (!runId || runRef.current === runId)
        ) {
          retrySettleRef.current = null;
          setRetrySettling(false);
        }
        setSending(false);
        void refresh();
      })
      .then((fn) => track(fn));
    void api
      .onMultiChatSummaryStarted((payload) => {
        if (disposed) return;
        if (payload.chat_id !== chatIdRef.current) return;
        if (!summarizingRef.current) return;
        summaryStreamIdRef.current = payload.summary_id;
      })
      .then((fn) => track(fn));
    void api
      .onMultiChatSummaryDelta((payload) => {
        if (disposed) return;
        if (payload.chat_id !== chatIdRef.current) return;
        if (!summarizingRef.current) return;
        if (payload.summary_id !== summaryStreamIdRef.current) return;
        setSummaryLive((current) => (current ?? "") + payload.delta);
      })
      .then((fn) => track(fn));
    return () => {
      disposed = true;
      unlisten.forEach((fn) => fn());
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  const freeModels = useMemo(
    () =>
      vendors.flatMap((vendor) =>
        vendor.models.map((model) => ({
          vendor: vendor.id,
          vendorLabel: vendor.label,
          badge: vendor.badge,
          color: vendor.color,
          loginState: vendor.login_state,
          ...model,
        })),
      ),
    [vendors],
  );

  useEffect(() => {
    // 等待新广播/重试的受理回执期间不做终态校正（codex r12 P2）：roundRef
    // 仍是上一轮，同会话重选读回旧快照的终态不得提前解锁 sending。
    if (awaitingReceiptRef.current) return;
    // 受理门（retrySettle）未结算时也不校正：由 applyChat 按 minAttempts
    // 判定，旧快照的终态不得绕过受理门清掉重试忙碌。
    if (retrySettleRef.current) return;
    const last = chat?.rounds[chat.rounds.length - 1];
    // 只认**本次派发轮次**的终态（codex r11 P1）：受理回执前的旧详情
    // 不得把 sending 清掉（那会让忙碌判定提前归零）。
    if (
      last &&
      last.id === roundRef.current &&
      last.attempts.length > 0 &&
      last.attempts.every((attempt) => TERMINAL.includes(attempt.state))
    ) {
      setSending(false);
    }
  }, [chat]);

  const latestRound = chat?.rounds[chat.rounds.length - 1];
  const allDone =
    !!latestRound &&
    latestRound.attempts.length > 0 &&
    latestRound.attempts.every((attempt) => TERMINAL.includes(attempt.state));
  const hasRunning =
    !!chat &&
    chat.rounds.some((round) =>
      round.attempts.some(
        (attempt) => attempt.state === "running" || attempt.state === "queued",
      ),
    );
  /** 在途请求上报（问题 4 / codex r3 P1）：App 的侧栏导航据此决定是否先
   *  确认，异步回执则比对 gen——每次「空闲→忙碌」上升沿 +1，旧许可在
   *  「结束后又开新轮」时自然过期。busy 计算与 leaveCurrent 同一口径。 */
  // 运行态只认**当前会话**的详情（codex r10/r11 P1）：切到 B 的加载窗口
  // 里 chat 仍是 A 的旧快照，旧轮的 hasRunning 不得把空闲的 B 算作忙碌
  //（否则再离开会向空闲的 B 发取消、登记出误伤下一轮的意图）。
  const runningCurrent =
    chat !== null && chat.id === chatIdRef.current && hasRunning;
  // 派发在途只算**发起派发的会话**（codex r12 P1）：切到 B 后 A 的 IPC 尚未
  // 结算的窗口里，B 不得继承忙碌（否则离开空闲的 B 会登记出误杀下一轮的
  // 取消意图）。IPC 结算时清除，后续详情刷新窗口由受理门单独覆盖。
  const dispatchPendingCurrent =
    dispatchPending !== null && dispatchPending.chatId === chatIdRef.current;
  const busyForNav =
    sending ||
    summarizing ||
    previewBusy ||
    retrySettling ||
    dispatchPendingCurrent ||
    runningCurrent;
  const busyGenRef = useRef(0);
  const prevBusyForNavRef = useRef(false);
  /** 卸载清理用（codex r8）：只在本页**确实忙碌**时补发取消——空闲关闭
   *  的防御性取消会在后端留下「取消意图」，误伤 1.5 秒内的下一次发送。 */
  const busyForNavRef = useRef(false);
  busyForNavRef.current = busyForNav;
  useEffect(() => {
    if (busyForNav && !prevBusyForNavRef.current) busyGenRef.current += 1;
    prevBusyForNavRef.current = busyForNav;
    onBusyChangedRef.current?.(busyForNav, busyGenRef.current);
  }, [busyForNav]);

  // 有在途请求时离开需确认（Android 返回键与按钮同一路径）。previewBusy
  // 与 leaveCurrent 同口径：覆盖确认→回执窗口（codex r7 P2 773）。
  /** 已派发取消标记（codex r8 P1 / r9 P1）：绑到「会话 + 活动代次」——
   *  一次离开只取消一次；换会话或开始新活动后标记失效，卸载清理照常补发。 */
  const cancelDispatchedRef = useRef<{ chatId: string | null; gen: number } | null>(
    null,
  );
  const requestClose = () => {
    // 关闭入口与侧栏/页内切换同一忙碌口径（codex r6 P1）：重试受理待确认
    // 也计入——否则返回/Esc/安卓返回会无确认卸载页面并取消重试。
    if (!busyForNav) {
      onClose();
      return;
    }
    // 与页内离开共用同一在途结算（codex r9）：等待同一次确认与取消，
    // 不重复弹窗、不重复派发取消。取消成功才关页（codex r8 P1）。
    void (async () => {
      if (!(await leaveCurrent())) return;
      // 等待回执期间本实例可能已卸载/用户已重开视图（codex r11 P1）：
      // 迟到的旧回执不得把（重新打开的）页面关掉。
      if (unmountedRef.current) return;
      onClose();
    })();
  };
  /** 视图内返回分派（codex r7 P2）：所有浮层共用一个返回注册，按**当前
   *  实际可见层级**依次关闭——多个独立注册在设置/抽屉遮挡后再露出时会
   *  按声明顺序重排，导致先关错层。handle 的 ref 每渲染刷新，闭包读到
   *  当次状态。被上层覆盖（suspendBack）时整体让位。 */
  const backDispatch = () => {
    if (preview !== null) {
      dismissPreview();
      return;
    }
    if (summaryOpen) {
      setSummaryOpen(false);
      return;
    }
    if (activeParticipant !== null) {
      setActiveParticipant(null);
      setEdit(null);
      return;
    }
    if (cardMenu !== null) {
      setCardMenu(null);
      return;
    }
    if (addOpen) {
      setAddOpen(false);
      return;
    }
    if (listOpen) {
      setListOpen(false);
      return;
    }
    requestClose();
  };
  // 被上层覆盖时暂停（codex r5 基线 P2 / r7 P2）：单一注册点，层级由
  // backDispatch 在触发时刻按状态判定。
  useBackClose(!suspendBack, backDispatch);
  // 切会话时复位添加面板的选型（codex r8 P2：合并返回钩子时丢了这段）：
  // 避免把 A 选的模型/档位/联网选项带进 B 直接添加。
  useEffect(() => {
    setPicked(null);
    setAddEffort("");
    setAddSearch(false);
  }, [chat?.id]);
  // 关闭预览必须同时清掉票据与动作（codex r1 P1-1）：只清 preview 会让
  // requestSend 的守卫（previewAction 残留）把广播/单席发送永久静默拦截。

  // 卡片右键菜单的收起（问题 5）：切会话/开预览时收起；外点与 Esc 见下方
  // effect（chatMenu 同款监听；卡片自带 data-multi-card，右键另一张卡片
  // 时旧菜单先关、卡片自己的 onContextMenu 再开新菜单）。
  useEffect(() => {
    setCardMenu(null);
  }, [chat?.id, preview]);
  useEffect(() => {
    if (!cardMenu) return;
    // 外点用 pointerdown（与 roomMenu 同口径）：触摸/笔的按下也关闭菜单。
    const onDown = (e: PointerEvent) => {
      const t = e.target as Element | null;
      if (t?.closest?.("[data-multi-card-menu]")) return;
      setCardMenu(null);
    };
    const onCtx = (e: MouseEvent) => {
      const t = e.target as Element | null;
      if (
        t?.closest?.("[data-multi-card-menu]") ||
        t?.closest?.("[data-multi-card]")
      ) {
        return;
      }
      setCardMenu(null);
    };
    // Esc 由视图的单一返回分派（backDispatch）统一处理（codex r8 P2）：
    // 这里不再注册第二条 window 监听，避免同一次 Esc 被处理两次。
    window.addEventListener("pointerdown", onDown);
    window.addEventListener("contextmenu", onCtx);
    return () => {
      window.removeEventListener("pointerdown", onDown);
      window.removeEventListener("contextmenu", onCtx);
    };
  }, [cardMenu]);

  /** 切换/新建/删除前：有在途请求时确认并取消当前会话。
   *  previewBusy 覆盖「确认→回执」的窗口（codex r6 P2 1159）：重试/总结
   *  已确认但尚未拿到回执时，离开守卫同样按忙碌处理。 */
  /** 离开确认在途的共享 Promise（codex r9）：等待取消回执期间用户再点
   *  别的入口时复用同一次结算，不重复弹确认、不重复派发取消。 */
  const leaveInFlightRef = useRef<Promise<boolean> | null>(null);
  const leaveCurrent = async (
    options?: { skipConfirm?: boolean },
  ): Promise<boolean> => {
    if (leaveInFlightRef.current) return leaveInFlightRef.current;
    // 与 busyForNav 同口径（codex r11 P1）：旧详情的运行态不得参与判断。
    if (!busyForNav) return true;
    // App 的 requestMultiNav 已确认过一次（codex r10 P2）：经注册调用器
    // 进来时跳过重复弹窗。
    if (
      !options?.skipConfirm &&
      !window.confirm("当前对比会话有进行中的请求，切换将取消它，继续？")
    ) {
      return false;
    }
    const scopeChatAtStart = chatIdRef.current;
    const scopeGenAtStart = busyGenRef.current;
    const run = (async () => {
      if (scopeChatAtStart) {
        cancelDispatchedRef.current = {
          chatId: scopeChatAtStart,
          gen: scopeGenAtStart,
        };
        try {
          // 等取消被后端接纳再放行（codex r8 P1）：落库失败时留在本页，
          // 模型请求不会被「假取消」后继续在后台跑。
          await api.multiChatCancel(scopeChatAtStart);
        } catch (error) {
          cancelDispatchedRef.current = null;
          onError?.(`取消失败，留在本页：${String(error)}`);
          return false;
        }
      }
      // 等待回执期间用户换了会话或开始了新活动（如确认了新的总结，
      // codex r10 P1）：旧回执不得清掉新活动的状态、也不得放行离开。
      if (
        chatIdRef.current !== scopeChatAtStart ||
        busyGenRef.current !== scopeGenAtStart
      ) {
        return false;
      }
      setSending(false);
      setSummarizing(false);
      summarizingRef.current = false;
      // 已确认取消：受理待确认的忙碌随之解除（codex r5 基线 P1）。
      retrySettleRef.current = null;
      setRetrySettling(false);
      return true;
    })();
    leaveInFlightRef.current = run.finally(() => {
      leaveInFlightRef.current = null;
    });
    return run;
  };
  leaveCurrentRef.current = leaveCurrent;

  /** 移除席位共用流程（2026-12-09 问题 5）：详情浮层与卡片右键菜单走同一
   *  确认/移除/收尾路径。closeEdit 传详情浮层的编辑实例身份（chatId/epoch/
   *  editSeq）：回执时三者仍匹配才关详情层——切走会话/换代/换编辑实例时
   *  迟到的回执不得关闭别的实例（codex r1 P1-7 / r2 P1 1126 同判据）。卡片
   *  菜单不传 closeEdit（详情层此刻必然关闭，无编辑实例可关）。后端的 A12
   *  名单互斥门会拒绝在途任务中的移除，错误由 onError 呈现。 */
  const removeParticipantFlow = (
    participantId: string,
    participantLabel: string,
    closeEdit?: { chatId: string; epoch: number; editSeq: number },
  ) => {
    if (!window.confirm(`从对比中移除「${participantLabel}」？`)) return;
    const scopeChat = chatIdRef.current;
    void api
      .multiChatRemoveParticipant(participantId)
      .then(() => {
        // 席位名单变化：无论页面身份如何，数据库已变——侧栏摘要
        // 每次成功移除都刷新（codex r2 P2 MultiChatView:1653）。
        onSessionChangedRef.current?.();
        // 名单刷新只按**会话选择身份**（codex r3 P2 1717 / r4 P2 1749）：
        // 同会话内切到别的席位或发送/重试推进了代次都不挡刷新——refresh
        // 自身会按 epoch/seq 丢弃过期响应。刷新可能被随后的发送/重试淘汰：
        // 置待刷新标记，提交失败分支补刷（codex r5 P2 1766）。
        rosterDirtyRef.current = true;
        if (chatIdRef.current === scopeChat) {
          void refresh();
        }
        if (!closeEdit) return;
        // 关闭详情层则要求「还是同一个编辑实例」。
        if (
          chatIdRef.current !== closeEdit.chatId ||
          viewEpochRef.current !== closeEdit.epoch ||
          editSeqRef.current !== closeEdit.editSeq
        ) {
          return;
        }
        setActiveParticipant(null);
        setEdit(null);
      })
      .catch((error) => onError?.(String(error)));
  };

  /** createChat 的渲染期镜像（codex r5 P2 525）：外部注册的调用器转发到
   *  最新闭包，离开守卫读到的是当次真实的发送/总结/运行态。镜像在
   *  createChat 声明之后赋值（声明前不能求值它）。 */
  const createChatRef = useRef<() => void>(() => undefined);
  /** 共用的新建在途 Promise（codex r5 P2 755 / r6 P2 902）：主动新建、
   *  删除末条兜底、挂载兜底三个入口共用——在途时后到者**等待同一请求**，
   *  不再各落一条空会话。失败吞进 Promise（返回 null），由调用方决定。 */
  const createInFlightRef = useRef<Promise<MultiChatDto | null> | null>(null);
  const createChatOnce = async (): Promise<MultiChatDto | null> => {
    const pending = createInFlightRef.current;
    if (pending) return pending;
    const request = (async () => {
      try {
        return await api.multiChatCreate();
      } catch (error) {
        onError?.(String(error));
        return null;
      }
    })();
    createInFlightRef.current = request.finally(() => {
      createInFlightRef.current = null;
    });
    return request;
  };
  const createChat = async () => {
    try {
      await runCreateChat();
    } finally {
    }
  };
  createChatRef.current = createChat;
  const runCreateChat = async () => {
    // 意图先于等待登记（codex r3/r11 P2）：App 推进前景代次——较早的
    // revive/仅本机回执不得覆盖；与 App 的跨页导航共用取消回执时，各自的
    // 最新导航才能胜出。
    onNavigateIntentRef.current?.();
    // 代次在**首次 await 之前**捕获（codex r12 P2）：等待取消回执期间用户
    // 重选当前会话/点了侧栏（推进选择或前景代次），本次新建即作废——
    // 否则等待结束后读到的代次会被当成自己的基线，回执反而抢走页面。
    const fgAtIntent = getForegroundEpoch?.() ?? null;
    const selectSeqAtIntent = selectSeqRef.current;
    if (!(await leaveCurrent())) return;
    if (selectSeqRef.current !== selectSeqAtIntent) return;
    if (fgAtIntent !== null && (getForegroundEpoch?.() ?? null) !== fgAtIntent) {
      return;
    }
    // 会话切换统一撤销登录（新建路径不走 selectChat）。
    void login.cancel();
    setBusy(true);
    const scopeChat = chatIdRef.current;
    const scopeEpoch = viewEpochRef.current;
    try {
      const genBeforeCreate = busyGenRef.current;
      const created = await createChatOnce();
      // 共用在途请求失败（null）：createChatOnce 已 toast。
      if (!created) return;
      // 已落库：无论实例是否存活，先同步侧栏摘要（codex r4 P2 751）。
      onSessionChangedRef.current?.();
      // 视图已卸载：回执不再触碰任何状态/上报（codex r3 P1
      // MultiChatView:759）——旧实例不得改写 App 的当前选中。
      if (unmountedRef.current) return;
      // 创建回执统一核墓碑（R27-10）：等待期间已被删除（列表先到后删除）的
      // 会话既不进列表也不选中。
      if (deletedIdsRef.current.has(created.id)) {
        setListOpen(false);
        return;
      }
      // 等待期间用户已选了别的会话（R22-09）：新会话只进列表，不夺走当前页。
      // 期间开始了新活动（发送/重试/总结）同样不夺页（codex r8 P1）：
      // 新建回执不得切走刚启动的总结/重试。
      if (
        chatIdRef.current !== scopeChat ||
        viewEpochRef.current !== scopeEpoch ||
        busyGenRef.current !== genBeforeCreate ||
        selectSeqRef.current !== selectSeqAtIntent ||
        // 创建 IPC 期间发生的跨页导航（不进 selectChat、不推进 selectSeq 的
        // 缺行 Bot revive 等）由前景代次兜住（codex r13 dsh P2）：回执不得
        // 夺走较晚点击建立的导航。
        (fgAtIntent !== null && (getForegroundEpoch?.() ?? null) !== fgAtIntent)
      ) {
        // 过期分支只合并条目（codex r9 P2）：不收起用户等待期间打开的列表。
        setChats((list) =>
          list.some((item) => item.id === created.id) ? list : [created, ...list],
        );
        return;
      }
      // 新建与换页走同一套复位（R21-10）：旧操作、预览与暂存 done 都不得带入。
      viewEpochRef.current += 1;
      requestSeqRef.current += 1;
      chatIdRef.current = created.id;
      onActiveChatChangedRef.current?.(created.id);
      // 侧栏入口的新建成功：App 收起抽屉（codex r6 P2 App:395）。
      onAfterCreateRef.current?.();
      setChat(created);
      setChats((list) =>
        list.some((item) => item.id === created.id) ? list : [created, ...list],
      );
      setListOpen(false);
      setActiveParticipant(null);
      setEdit(null);
      setLive({});
      setSummaryLive(null);
      loadingChatRef.current = null;
      setSending(false);
      setSummarizing(false);
      summarizingRef.current = false;
      activeAttemptsRef.current.clear();
      attemptIdsRef.current = new Set();
      summaryStreamIdRef.current = "";
      awaitingReceiptRef.current = false;
      pendingDoneRef.current = [];
      dismissPreview();
      setPreviewBusy(false);
    } catch (error) {
      onError?.(String(error));
    } finally {
      setBusy(false);
    }
  };

  const deleteChat = async (id: string) => {
    // 先确认删除再执行离开取消（codex r9 基线 P2）：用户放弃删除时
    // 原轮次不受影响。
    if (!window.confirm("删除这个对比会话？所有参与者的线程与总结将一并删除。")) return;
    if (id === chatIdRef.current && !(await leaveCurrent())) return;
    try {
      await api.multiChatDelete(id);
      // 删除已落库：无论实例是否存活，先同步侧栏摘要（codex r4 P2 751）。
      onSessionChangedRef.current?.();
      // 视图已卸载：主删除回执不得再上报选中/做接替选择（codex r4 P1 806）
      // ——旧实例把 App 的选中改成接替会话，会误导后续删除关掉正在显示
      // 别的会话的视图。删除已落库，把 id 交给 App 转发**当前实例**清理
      //（codex r5 P2 825）：新实例的会话菜单/详情不再保留它。
      if (unmountedRef.current) {
        onExternalDeletedRef.current?.(id);
        return;
      }
      // 删除墓碑 + 立即从权威镜像移除（R25-10）：迟到的详情回执不能在
      // `applyChat` 里把已删项加回列表；函数式更新也不覆盖并发新增/删除。
      deletedIdsRef.current.add(id);
      chatsRef.current = chatsRef.current.filter((item) => item.id !== id);
      setChats((list) => list.filter((item) => item.id !== id));
      if (chatIdRef.current === id) {
        // 当前会话已删：重试受理标记随页面失效（codex r8 P2：删除请求在途
        // 期间到达的重试回执会重新置位，必须在这里再清一次）。
        retrySettleRef.current = null;
        setRetrySettling(false);
        // 先撤销选择与详情代次（R25-10）：在等待接替会话前，旧详情回执已
        // 不可能通过身份检查，也不会把已删会话重新加回。
        viewEpochRef.current += 1;
        requestSeqRef.current += 1;
        chatIdRef.current = null;
        onActiveChatChangedRef.current?.(null);
        loadingChatRef.current = null;
        setChat(null);
        setSending(false);
        setSummarizing(false);
        summarizingRef.current = false;
        const rest = chatsRef.current;
        if (rest[0]) {
          await selectChat(rest[0].id, { skipLeave: true });
        } else {
          void login.cancel();
          const scopeEpoch = viewEpochRef.current;
          // 与主动新建共用在途 Promise（codex r5 P2 755 / r6 P2 902）。
          const created = await createChatOnce();
          if (!created) return;
          // 已落库：无论实例是否存活，先同步侧栏摘要（codex r4 P2 751）。
          onSessionChangedRef.current?.();
          // 视图已卸载：回执不再触碰任何状态/上报（codex r3 P1
          // MultiChatView:759）。
          if (unmountedRef.current) return;
          // 创建回执统一核墓碑（R27-10）：不复活已删除的会话。
          if (!deletedIdsRef.current.has(created.id)) {
            setChats((list) =>
              list.some((item) => item.id === created.id) ? list : [created, ...list],
            );
          }
          // 等待期间用户已手动选了别的会话（R23-11/R25-10）：只补列表，不夺页。
          if (viewEpochRef.current !== scopeEpoch || chatIdRef.current !== null) {
            return;
          }
          if (deletedIdsRef.current.has(created.id)) {
            return;
          }
          // 与新建/换页同一复位（R22-09）。
          viewEpochRef.current += 1;
          requestSeqRef.current += 1;
          chatIdRef.current = created.id;
          onActiveChatChangedRef.current?.(created.id);
          setChat(created);
          loadingChatRef.current = null;
          setLive({});
          setSummaryLive(null);
          setSending(false);
          setSummarizing(false);
          summarizingRef.current = false;
          activeAttemptsRef.current.clear();
          attemptIdsRef.current = new Set();
          summaryStreamIdRef.current = "";
          awaitingReceiptRef.current = false;
          pendingDoneRef.current = [];
          dismissPreview();
          setPreviewBusy(false);
        }
      }
    } catch (error) {
      onError?.(String(error));
    }
  };

  const add = async (
    vendorId: string,
    model: string,
    effort: string | null,
    search: boolean,
  ) => {
    // 只写当前**已加载**的会话（R26-07）：详情失败/加载中时旧页面不能把
    // 参与者写进尚未加载的目标会话。
    const target = chat?.id;
    if (!target || target !== chatIdRef.current) return;
    const panelSeq = addPanelSeqRef.current;
    setBusy(true);
    try {
      await api.multiChatAddParticipant(target, vendorId, model, effort, search);
      // 已落库：名单待刷新（codex r8 P2）——refresh 失败/被淘汰时旧名单
      // 不会一直留着，下一次成功应用详情时由 applyChat 清除并纠正。
      rosterDirtyRef.current = true;
      // 回执只确认成功，详情一律走带代次守卫的 refresh（codex r7 P1）：
      // 直接把回执快照 applyChat 会绕过 epoch/seq 检查——迟到的旧快照能
      // 把正在重试的轮次写回旧终态，进而清掉离开保护的忙碌标记。
      if (chatIdRef.current === target) {
        await refresh(target);
      }
      // 只关闭发起本次添加的面板实例（codex r8/r9 P2）：表单复位同样按
      // 发起时的会话与面板代次约束，迟到的回执不得清空用户重开面板的输入。
      if (
        addPanelSeqRef.current === panelSeq &&
        chatIdRef.current === target
      ) {
        setAddOpen(false);
        setPicked(null);
        setAddEffort("");
        setAddSearch(false);
      }
      // 席位名单变化：侧栏摘要同步（席位数与排序，codex r1 P2-1）。
      onSessionChangedRef.current?.();
    } catch (error) {
      onError?.(String(error));
    } finally {
      setBusy(false);
    }
  };

  const startLogin = (vendorId: string) => {
    // 详情身份门（R27-11）：目标会话详情未加载时渲染的是旧卡片，旧卡片不得
    // 为别的会话发起全局登录窗口（凭据会提交到全局登录态）。
    if (!detailReady) return;
    void login.begin(vendorId);
  };

  /** 发送统一入口（键盘与按钮同源，2026-12-09 问题 2）：预览/忙碌/在途任一
   *  存在即拒绝——Enter 在预览弹窗打开时不再二次签票。participantId 提供时
   *  走单席发送（参与者详情页继续对话，问题 4）。 */
  const requestSend = async (text: string, participantId?: string) => {
    if (previewHoldActive() || preview || previewAction || previewBusy || sending || hasRunning) return;
    const scopeChat = chatIdRef.current;
    // 详情未加载完成时界面仍是旧页（R23-11）：不允许用旧正文给新会话签预览。
    if (!scopeChat || !text.trim() || loadingChatRef.current || chat?.id !== scopeChat) {
      return;
    }
    const scopeEpoch = viewEpochRef.current;
    // 冻结预览时的原始草稿（R25-09）：确认后的清稿只在草稿未被再次编辑时生效。
    // 草稿按 scope 隔离（2026-12-09）：广播 = 会话键；单席 = `会话::席位`。
    const draftKey = participantId ? `${scopeChat}::${participantId}` : scopeChat;
    const rawDraft = drafts[draftKey] ?? "";
    // 同步持有（codex r2 P2 MultiChatView:881 / r3 P2 MultiChatView:928）：
    // 从在途到预览关闭由持有者全程占位；持有者按**对象身份**判定——失败或
    // 被身份检查丢弃的旧签票只能释放自己的锁，不得解除别的会话正在等待的
    // 锁；成功时持有延续到 dismissPreview/确认收尾。
    const hold = { chatId: scopeChat, epoch: scopeEpoch };
    previewHoldRef.current = hold;
    try {
      const ticket = await api.multiChatPreview({
        chatId: scopeChat,
        kind: "send",
        text,
        participantId: participantId ?? null,
      });
      // 预览回执按发起时的页面身份写入（R22-09）：期间切页/换代即丢弃。
      if (chatIdRef.current !== scopeChat || viewEpochRef.current !== scopeEpoch) {
        if (previewHoldRef.current === hold) previewHoldRef.current = null;
        return;
      }
      setPreviewAction({ type: "send", text, draft: rawDraft, participantId });
      setPreview(ticket);
    } catch (error) {
      if (previewHoldRef.current === hold) previewHoldRef.current = null;
      onError?.(String(error));
    }
  };

  const requestRetry = async (participantId: string, roundId: string) => {
    if (previewHoldActive() || preview || previewAction || previewBusy) return;
    const scopeChat = chatIdRef.current;
    if (!scopeChat || loadingChatRef.current || chat?.id !== scopeChat) return;
    const scopeEpoch = viewEpochRef.current;
    const hold = { chatId: scopeChat, epoch: scopeEpoch };
    previewHoldRef.current = hold;
    try {
      const ticket = await api.multiChatPreview({
        chatId: scopeChat,
        kind: "retry",
        roundId,
        participantId,
      });
      if (chatIdRef.current !== scopeChat || viewEpochRef.current !== scopeEpoch) {
        if (previewHoldRef.current === hold) previewHoldRef.current = null;
        return;
      }
      setPreviewAction({ type: "retry", participantId, roundId });
      setPreview(ticket);
    } catch (error) {
      if (previewHoldRef.current === hold) previewHoldRef.current = null;
      onError?.(String(error));
    }
  };

  const requestSummary = async () => {
    if (previewHoldActive() || preview || previewAction || previewBusy) return;
    const scopeChat = chatIdRef.current;
    if (!scopeChat || !latestRound || loadingChatRef.current || chat?.id !== scopeChat) {
      return;
    }
    const scopeEpoch = viewEpochRef.current;
    const hold = { chatId: scopeChat, epoch: scopeEpoch };
    previewHoldRef.current = hold;
    try {
      const ticket = await api.multiChatPreview({
        chatId: scopeChat,
        kind: "summary",
        roundId: latestRound.id,
        summarizerModel: summarizer,
        summarizerEffort: summarizerEffort || null,
        summarizerSearch:
          !summarizer.startsWith("paid") && summarizerSearch,
        template,
      });
      if (chatIdRef.current !== scopeChat || viewEpochRef.current !== scopeEpoch) {
        if (previewHoldRef.current === hold) previewHoldRef.current = null;
        return;
      }
      setPreviewAction({
        type: "summary",
        summarizerModel: summarizer,
        summarizerEffort: summarizerEffort || null,
        summarizerSearch:
          !summarizer.startsWith("paid") && summarizerSearch,
        template,
        roundId: latestRound.id,
      });
      setPreview(ticket);
      setSummaryOpen(false);
    } catch (error) {
      if (previewHoldRef.current === hold) previewHoldRef.current = null;
      onError?.(String(error));
    }
  };

  /** 签票确认的派发代次（codex r10）：A 的刷新收尾不得清掉同会话 B 的
   *  提交忙碌标记——只有最新一次派发的收尾才复位 previewBusy。 */
  const previewDispatchSeqRef = useRef(0);
  const confirmPreview = async () => {
    const id = chatIdRef.current;
    if (!id || !preview || !previewAction) return;
    const dispatchSeq = ++previewDispatchSeqRef.current;
    // 每次确认派发（发送/重试/总结）都推进活动代次（codex r4 P1）：旧轮
    // 尾声到新操作之间聚合 busy 可能始终为真（旧 hasRunning → previewBusy →
    // 新 running），仅靠上升沿识别不了新任务——离开许可绑定此代次后才能
    // 作废旧许可。同步上报：App 侧不得读到过期 gen。
    busyGenRef.current += 1;
    onBusyChangedRef.current?.(busyForNav, busyGenRef.current);
    // 异步收尾的作用域：会话 + 本次操作代次（R20-10）。
    let scopeEpoch = viewEpochRef.current;
    setPreviewBusy(true);
    try {
      if (previewAction.type === "send") {
        setSending(true);
        // 提交后旧详情一律失效：旧响应不得回退本次的轮次/尝试状态。
        viewEpochRef.current += 1;
        const submitEpoch = viewEpochRef.current;
        scopeEpoch = submitEpoch;
        // 持有者随代次同步迁移（codex r3 P2 MultiChatView:928）：确认失败时
        // 保留的预览继续持锁（持有者的 epoch 与新代次一致）。
        if (previewHoldRef.current) {
          previewHoldRef.current = { ...previewHoldRef.current, epoch: submitEpoch };
        }
        awaitingReceiptRef.current = true;
        pendingDoneRef.current = [];
        setDispatchPending({ chatId: id });
        const receipt = await api.multiChatSend(
          id,
          previewAction.text,
          preview.preview_id,
        );
        // 受理后按**预览时冻结的原稿**条件清稿（R25-09）：即使已切页也要清
        // 所属会话的旧稿；期间对同一会话的新编辑（原值不同）保留。草稿键与
        // 发起时的 scope 一致（广播=会话键；单席=`会话::席位`）。
        const sentDraft = previewAction.draft;
        const scopeKey = previewAction.participantId
          ? `${id}::${previewAction.participantId}`
          : id;
        setDrafts((current) =>
          current[scopeKey] === sentDraft ? { ...current, [scopeKey]: "" } : current,
        );
        // 发送受理成功（新轮已建）：侧栏摘要同步。
        onSessionChangedRef.current?.();
        // 回执属于提交时的页面：期间切走会话/切页一律不碰当前页状态（R19-13/R20-10）。
        // 过期结果直接丢弃——等待位与暂存回执属于新页面，清掉会让新提交永远等不到。
        if (chatIdRef.current !== id || viewEpochRef.current !== submitEpoch) {
          return;
        }
        // 新 round 的增量可能早于 refresh 到达：先登记本轮 id 与 run 身份。
        roundRef.current = receipt.round_id;
        runRef.current = receipt.run_id;
        awaitingReceiptRef.current = false;
        // 受理后详情刷新尚未返回时不得判空闲（codex r11 P1）：复用重试的
        // 确认门——快照里出现该回合（≥1 次尝试）或匹配的 done 到达才解除。
        retrySettleRef.current = {
          roundId: receipt.round_id,
          minAttempts: 1,
        };
        setRetrySettling(true);
        // IPC 已结算：派发在途标记到此为止（codex r12 P1）——详情刷新窗口
        // 由受理门（retrySettle）单独覆盖，不再挂全局忙碌。
        setDispatchPending(null);
        // 重放暂存的 done：按会话 + 本轮/本 run 完整身份匹配（R19-13）；
        // run 缺失（极快完成且后端未带）时回退 round。
        const matched = pendingDoneRef.current.find(
          (item) =>
            item.chatId === id &&
            item.roundId === receipt.round_id &&
            (item.runId === receipt.run_id || !item.runId),
        );
        pendingDoneRef.current = [];
        if (matched) {
          setSending(false);
          // 本轮已完成：受理确认门一并解除（codex r11）。
          retrySettleRef.current = null;
          setRetrySettling(false);
        }
        // 部分目标身份已变：它们本轮没有派发，需要单独重新确认（R14-06）。
        if (receipt.needs_confirmation.length > 0) {
          onError?.(
            `以下目标本轮未发送，请重新确认：${receipt.needs_confirmation.join("、")}`,
          );
        }
      } else if (previewAction.type === "retry") {
        viewEpochRef.current += 1;
        const retryEpoch = viewEpochRef.current;
        scopeEpoch = retryEpoch;
        // 持有者随代次同步迁移（同 send 分支，codex r3 P2 MultiChatView:928）。
        if (previewHoldRef.current) {
          previewHoldRef.current = { ...previewHoldRef.current, epoch: retryEpoch };
        }
        awaitingReceiptRef.current = true;
        pendingDoneRef.current = [];
        setDispatchPending({ chatId: id });
        const retryReceipt = await api.multiChatRetry(
          id,
          previewAction.participantId,
          previewAction.roundId,
          preview.preview_id,
        );
        if (chatIdRef.current !== id || viewEpochRef.current !== retryEpoch) {
          // 过期重试回执直接丢弃（R20-10）：不清当前页的等待位/暂存。
          return;
        }
        roundRef.current = retryReceipt.round_id;
        runRef.current = retryReceipt.run_id;
        awaitingReceiptRef.current = false;
        // 重试已受理：在详情确认前保持「忙碌」（codex r5 基线 P1）——否则
        // previewBusy 清零 + 旧详情终态会让离开守卫误判空闲。确认条件：
        // 该回合的尝试数达到受理前+1（codex r6 P1，旧快照不得提前清除）。
        const attemptsBefore =
          chat?.rounds.find((round) => round.id === retryReceipt.round_id)
            ?.attempts.length ?? 0;
        retrySettleRef.current = {
          roundId: retryReceipt.round_id,
          minAttempts: attemptsBefore + 1,
        };
        setRetrySettling(true);
        // IPC 已结算：同上，派发在途标记到此为止（codex r12 P1）。
        setDispatchPending(null);
        const matchedRetry = pendingDoneRef.current.find(
          (item) =>
            item.chatId === id &&
            item.roundId === retryReceipt.round_id &&
            (item.runId === retryReceipt.run_id || !item.runId),
        );
        pendingDoneRef.current = [];
        if (matchedRetry) {
          setSending(false);
          // 暂存回放已证明本回合完成（codex r13 dsh P2）：受理门一并解除，
          // 与发送分支的 matched 处理同口径。
          retrySettleRef.current = null;
          setRetrySettling(false);
        }
      } else {
        setSummarizing(true);
        setSummaryLive("");
        summaryStreamIdRef.current = "";
        await api.multiChatSummarize(
          id,
          previewAction.summarizerModel,
          previewAction.template,
          previewAction.roundId,
          previewAction.summarizerEffort,
          previewAction.summarizerSearch,
          preview.preview_id,
        );
        // 总结回执按发起时身份收尾（R22-09）：过期调用不得改写新页面状态。
        if (chatIdRef.current === id && viewEpochRef.current === scopeEpoch) {
          setSummaryLive(null);
          setSummarizing(false);
        }
      }
      if (
        chatIdRef.current === id &&
        viewEpochRef.current === scopeEpoch &&
        dispatchSeq === previewDispatchSeqRef.current
      ) {
        // 回执已到、派发结束（codex r9 P1）：先解除签票忙碌再读详情——
        // 否则刷新期间离开会把「已结束的派发」当成就绪取消，登记出误伤
        // 下一轮的取消意图。仅最新派发才允许复位（codex r10：A 的收尾
        // 不得清掉 B 的忙碌）。
        setPreviewBusy(false);
        dismissPreview();
        // 刷新显式指定原会话（R23-11）：过期收尾不得刷新新选页/推进请求序号。
        await refresh(id);
      }
    } catch (error) {
      // IPC 失败要复位等待位（R19-13），但只在本页本次操作仍在作用域内时做
      //（R20-10）：过期调用的失败不得清掉新提交的等待态。
      if (chatIdRef.current === id && viewEpochRef.current === scopeEpoch) {
        awaitingReceiptRef.current = false;
        pendingDoneRef.current = [];
        setSending(false);
        setSummarizing(false);
        setSummaryLive(null);
        // 提交失败不补读详情会让已移除席位留在页面（codex r5 P2 1766）：
        // 名单待刷新标记在位则补刷。标记不在这里清——补刷可能再次被淘汰，
        // 等待覆盖本次移除的详情**实际应用**后由 applyChat 清除（codex r6
        // P2 1228）。
        if (rosterDirtyRef.current) {
          void refresh();
        }
      }
      onError?.(String(error));
    } finally {
      // 收尾也按发起时的操作身份（R21-10 / r10/r11）：过期调用、或期间已有
      // 更新派发（B）时，不得清掉当前页面的忙碌态。
      if (dispatchSeq === previewDispatchSeqRef.current) {
        setDispatchPending(null);
      }
      if (
        chatIdRef.current === id &&
        viewEpochRef.current === scopeEpoch &&
        dispatchSeq === previewDispatchSeqRef.current
      ) {
        setPreviewBusy(false);
      }
    }
  };

  const cancelParticipant = async (participantId: string) => {
    if (!detailReady || !chat) return;
    try {
      await api.multiChatCancel(chat.id, participantId);
    } catch (error) {
      onError?.(String(error));
    }
  };

  const openParticipant = (participantId: string) => {
    if (!detailReady) return;
    const participant = chat?.participants.find((item) => item.id === participantId);
    if (!participant) return;
    // 编辑实例代次 +1（codex r2 P1 MultiChatView:1126）：保存/移除回据它判定
    // 「还是同一个编辑实例」——同一会话内切到别的席位后，旧席位的迟到回执
    // 不再清掉/关闭新席位的编辑与详情。
    editSeqRef.current += 1;
    setActiveParticipant(participantId);
    setEdit({
      model: participant.model,
      effort: participant.effort ?? "",
      search: participant.search,
      label: participant.label,
    });
  };

  const saveEdit = async () => {
    if (!detailReady || !chat || chat.id !== chatIdRef.current) return;
    const active = chat?.participants.find((item) => item.id === activeParticipant);
    if (!active || !edit) return;
    // 回执身份（codex r1 P1-7 / r2 P1 MultiChatView:1126）：期间切走会话/
    // 换代/换席位时，迟到回执不得关闭别的编辑实例；席位判据用编辑实例
    // 代次（打开席位即 +1），不读发起时闭包里的席位状态。
    const scopeChat = chat.id;
    const scopeEditSeq = editSeqRef.current;
    const scopeEpoch = viewEpochRef.current;
    setBusy(true);
    try {
      await api.multiChatUpdateParticipant(
        active.id,
        edit.model,
        edit.effort || null,
        edit.search,
        edit.label.trim() || null,
      );
      if (
        chatIdRef.current === scopeChat &&
        viewEpochRef.current === scopeEpoch &&
        editSeqRef.current === scopeEditSeq
      ) {
        setEdit(null);
      }
      // 席位配置变化（模型/档位/备注）也算会话集合变化：同步侧栏摘要
      //（codex r1 P2-1）。
      onSessionChangedRef.current?.();
      if (chatIdRef.current === scopeChat) {
        await refresh();
      }
    } catch (error) {
      onError?.(String(error));
    } finally {
      setBusy(false);
    }
  };

  const threadOf = (participantId: string) =>
    (chat?.messages || []).filter(
      (message) => message.participant_id === participantId,
    );

  // 详情就绪门（R24-09/R26-07）：输入框与**所有会话操作**（加/编/删模型、
  // 总结、重试）都只对「当前已加载的会话」开放；过渡期旧页面不可写。
  const composerReady = !!chat && chat.id === chatIdRef.current;
  const detailReady = composerReady;
  const input = composerReady && chat ? drafts[chat.id] ?? "" : "";
  /** 参与者 overlay 的草稿（`会话::席位` 键）：与单席发送的冻结/清稿同一 scope。 */
  const activeDraftKey =
    composerReady && chat && activeParticipant
      ? `${chat.id}::${activeParticipant}`
      : null;
  const activeInput = activeDraftKey ? drafts[activeDraftKey] ?? "" : "";
  const active = chat?.participants.find((p) => p.id === activeParticipant);
  const activeVendor = vendors.find((vendor) => vendor.id === active?.vendor);
  const activeLatestAttempt = latestRound?.attempts
    .filter((attempt) => attempt.participant_id === activeParticipant)
    .sort((a, b) => a.attempt_no - b.attempt_no)
    .slice(-1)[0];
  const activeLive = activeLatestAttempt ? live[activeLatestAttempt.id] : undefined;
  const activeStreaming =
    !!activeLatestAttempt &&
    (activeLatestAttempt.state === "running" || activeLatestAttempt.state === "queued");
  const editModelSpec = activeVendor?.models.find((model) => model.canonical === edit?.model);

  return (
    <div
      ref={rootRef}
      className={`absolute inset-0 z-40 flex flex-col bg-[#0f131b] text-gray-200 ${
        blockPointer ? "pointer-events-none" : ""
      }`}
    >
      <div className="flex items-center gap-2 border-b border-[#252b36] px-3 py-2">
        <button
          type="button"
          onClick={requestClose}
          className="rounded px-1 text-gray-400 hover:text-gray-200"
          aria-label="返回"
        >
          ←
        </button>
        <div className="min-w-0 truncate text-sm font-medium">
          {/* 顶栏标题优先取侧栏改名的最新值（问题 1，briefs 由 App 刷新）。 */}
          {chat ? briefTitle(chat.id, chat.title) : "多模型对比"}
        </div>
        <div className="text-[11px] text-gray-500">
          参与者 {chat?.participants.length || 0}
        </div>
        <button
          type="button"
          onClick={() => setListOpen((open) => !open)}
          className="ml-auto rounded-md border border-[#2a2f3a] px-2 py-1 text-xs hover:bg-[#1a2030]"
        >
          会话
        </button>
        <button
          type="button"
          disabled={!detailReady}
          onClick={() => {
            if (!detailReady) return;
            if (!addOpen) {
              addPanelSeqRef.current += 1;
              // 每次打开都是新的选择（codex r9 P2）：不复用上次的模型/档位。
              setPicked(null);
              setAddEffort("");
              setAddSearch(false);
            }
            setAddOpen((open) => !open);
          }}
          className="rounded-md border border-[#2a2f3a] px-2 py-1 text-xs hover:bg-[#1a2030] disabled:opacity-40"
        >
          ＋ 模型
        </button>
        <button
          type="button"
          disabled={!detailReady || !allDone || summarizing}
          onClick={() => {
            if (!detailReady) return;
            setSummaryOpen(true);
          }}
          className="rounded-md border border-indigo-400/40 px-2 py-1 text-xs text-indigo-200 hover:bg-indigo-500/10 disabled:opacity-40"
        >
          总结
        </button>
      </div>

      {listOpen && (
        <>
          <div
            ref={listPanelRef}
            className="max-h-[40%] overflow-y-auto border-b border-[#252b36] bg-[#141821] px-3 py-2"
            style={
              listPanelH != null
                ? {
                    height: Math.min(listPanelH, listPanelMaxH),
                    maxHeight: "none",
                  }
                : listPanelMaxH !== Number.POSITIVE_INFINITY
                  ? { maxHeight: listPanelMaxH }
                  : undefined
            }
          >
          <div className="mb-2 flex items-center justify-between">
            <span className="text-[11px] text-gray-500">已存对比会话</span>
            <button
              type="button"
              disabled={busy}
              onClick={() => void createChat()}
              className="rounded border border-[#2a2f3a] px-2 py-0.5 text-[11px] hover:bg-[#1a2030]"
            >
              新建
            </button>
          </div>
          {chats.map((item) => (
            <div
              key={item.id}
              className={`mb-1 flex items-center gap-2 rounded border px-2 py-1 text-xs ${
                item.id === chat?.id
                  ? "border-indigo-400/40 bg-indigo-500/10"
                  : "border-[#2a2f3a] hover:bg-[#1a2030]"
              }`}
            >
              <button
                type="button"
                className="min-w-0 flex-1 truncate text-left"
                onClick={() => void selectChat(item.id)}
              >
                {/* 行标题同样优先 briefs（问题 1）：侧栏改名后页内立即可见。 */}
                {briefTitle(item.id, item.title)}
                <span className="ml-2 text-[10px] text-gray-500">
                  {timeLabel(item.updated_ts)}
                </span>
              </button>
              <button
                type="button"
                onClick={() => void deleteChat(item.id)}
                className="text-[10px] text-red-400"
              >
                删除
              </button>
            </div>
          ))}
          </div>
          <PanelResizeHandle
            onDrag={(clientY) => {
              const height = clampPanelHeight("list", clientY);
              if (height == null) return;
              // 同步写 ref：pointerup 可能先于 React 提交渲染，收尾落盘读
              // ref 必须拿到当次拖动的最终值。
              listPanelHRef.current = height;
              setListPanelH(height);
            }}
            onEnd={() => {
              const height = listPanelHRef.current;
              if (height != null) {
                localStorage.setItem(MULTI_LIST_PANEL_H_KEY, String(height));
              }
            }}
            onReset={() => {
              setListPanelH(null);
              localStorage.removeItem(MULTI_LIST_PANEL_H_KEY);
            }}
            dragOwnerRef={dragOwnerRef}
            dragCleanupRef={dragCleanupRef}
          />
        </>
      )}

      {addOpen && (
        <>
          <div
            ref={addPanelRef}
            className="max-h-[45%] overflow-y-auto border-b border-[#252b36] bg-[#141821] px-3 py-2"
            style={
              addPanelH != null
                ? {
                    height: Math.min(addPanelH, addPanelMaxH),
                    maxHeight: "none",
                  }
                : addPanelMaxH !== Number.POSITIVE_INFINITY
                  ? { maxHeight: addPanelMaxH }
                  : undefined
            }
          >
          {vendors.map((vendor) => (
            <div key={vendor.id} className="mb-2">
              <div className="mb-1 flex items-center gap-1 text-[11px] text-gray-400">
                <span
                  className="flex h-4 w-4 items-center justify-center rounded-full text-[9px] text-white"
                  style={{ backgroundColor: vendor.color }}
                >
                  {vendor.badge}
                </span>
                {vendor.label}
                {vendor.login_state !== "ready" && (
                  <span className="text-amber-300">未登录</span>
                )}
                {vendor.catalog_stale && (
                  <span
                    className="text-amber-400/80"
                    title="该厂商的模型列表尚未从官网更新成功；当前显示上次成功获取的列表或内置列表"
                  >
                    模型列表未刷新
                  </span>
                )}
              </div>
              {vendor.models.map((model) => {
                const added = chat?.participants.some(
                  (participant) => participant.model === model.canonical,
                );
                const pickedHere = picked?.model.canonical === model.canonical;
                return (
                  <button
                    key={model.canonical}
                    type="button"
                    disabled={busy || added || !detailReady}
                    onClick={() => {
                      if (pickedHere) {
                        setPicked(null);
                        setAddEffort("");
                        setAddSearch(false);
                        return;
                      }
                      // r3-UI-C：点选模型（不立即添加），下方先选档位/联网。
                      setPicked({ vendorId: vendor.id, model });
                      setAddEffort(model.default_thinking ?? "");
                      setAddSearch(false);
                    }}
                    className={`mr-1 mb-1 rounded-md border px-2 py-1 text-[11px] text-gray-300 hover:bg-[#1a2030] disabled:opacity-40 ${
                      pickedHere
                        ? "border-indigo-400/60 bg-[#1a2030]"
                        : "border-[#2a2f3a]"
                    }`}
                  >
                    {model.label}
                    {added ? " ✓" : ""}
                  </button>
                );
              })}
            </div>
          ))}
          {/* r3-UI-C：加时即选档位/联网——加完后的「编辑参与者」保留可再调。 */}
          {picked && (
            <div className="mt-1 flex flex-wrap items-center gap-2 rounded-md border border-indigo-400/30 bg-[#12151d] px-2 py-1.5">
              <span className="max-w-[45%] truncate text-[11px] text-gray-300">
                {picked.model.label}
              </span>
              <label className="flex items-center gap-1 text-[11px] text-gray-400">
                <input
                  type="checkbox"
                  checked={addSearch && picked.model.web_search}
                  disabled={busy || !detailReady || !picked.model.web_search}
                  onChange={(event) => setAddSearch(event.target.checked)}
                />
                联网搜索（仅在模型声明支持时可用）
              </label>
              <select
                value={addEffort}
                onChange={(event) => setAddEffort(event.target.value)}
                disabled={busy || !detailReady || !picked.model.thinking_levels.length}
                aria-label="思考档位"
                title={
                  picked.model.thinking_levels.length
                    ? undefined
                    : "该模型的思考强度不可调"
                }
                className="rounded border border-[#2a2f3a] bg-[#0f131b] px-1.5 py-0.5 text-[11px] disabled:opacity-40"
              >
                <option value="">默认档位</option>
                {picked.model.thinking_levels.map((level) => (
                  <option key={level} value={level}>
                    {effortLabel(level)}
                  </option>
                ))}
              </select>
              <button
                type="button"
                disabled={busy || !detailReady}
                onClick={() => {
                  if (!picked) return;
                  void add(
                    picked.vendorId,
                    picked.model.canonical,
                    addEffort || null,
                    addSearch && picked.model.web_search,
                  );
                }}
                className="ml-auto rounded-md bg-indigo-500 px-2 py-1 text-[11px] text-white hover:bg-indigo-600 disabled:opacity-40"
              >
                添加
              </button>
            </div>
          )}
          {freeModels.length === 0 && (
            <p className="text-xs text-gray-500">模型列表为空，请先在模型菜单登录。</p>
          )}
          </div>
          <PanelResizeHandle
            onDrag={(clientY) => {
              const height = clampPanelHeight("add", clientY);
              if (height == null) return;
              // 同步写 ref：同上（收尾落盘读当次拖动的最终值）。
              addPanelHRef.current = height;
              setAddPanelH(height);
            }}
            onEnd={() => {
              const height = addPanelHRef.current;
              if (height != null) {
                localStorage.setItem(MULTI_ADD_PANEL_H_KEY, String(height));
              }
            }}
            onReset={() => {
              setAddPanelH(null);
              localStorage.removeItem(MULTI_ADD_PANEL_H_KEY);
            }}
            dragOwnerRef={dragOwnerRef}
            dragCleanupRef={dragCleanupRef}
          />
        </>
      )}

      <div className="flex-1 overflow-y-auto px-3 py-2">
        {chat?.participants.length === 0 && (
          <p className="mt-8 text-center text-xs text-gray-500">
            点击「＋ 模型」加入免费网页模型（未登录也可以先加）。
          </p>
        )}
        <div className="grid gap-2 md:grid-cols-2 xl:grid-cols-3">
          {chat?.participants.map((participant) => {
            const thread = threadOf(participant.id);
            const round = chat.rounds[chat.rounds.length - 1];
            const attempt = round?.attempts
              .filter((item) => item.participant_id === participant.id)
              .sort((a, b) => a.attempt_no - b.attempt_no)
              .slice(-1)[0];
            // 最新轮存在但本席没有 attempt（单席发送后的其他席位）：标记
            // 「未参与本轮」，正文回落该席线程的最后一条消息，不再显示
            // 「等待中…」（2026-12-09 问题 4）。
            const notParticipating = !!round && !attempt;
            const messages = thread.filter(
              (message) => !round || message.round_id === round.id,
            );
            const last = notParticipating
              ? thread[thread.length - 1]
              : messages[messages.length - 1];
            const chunk = attempt ? live[attempt.id] : undefined;
            const streaming =
              !!attempt &&
              (attempt.state === "running" || attempt.state === "queued");
            const previewText = streaming
              ? chunk?.text || "…"
              : notParticipating
                ? last?.content || ""
                : last?.content ||
                  (attempt?.error_code
                    ? `失败：${attempt.error_code}`
                    : "等待中…");
            return (
              <div
                key={participant.id}
                data-multi-card
                onContextMenu={(event) => {
                  // 右键直达「移除席位」（问题 5）：与详情浮层共用移除流程
                  // （后端 A12 名单互斥门负责在途任务时的拒绝与文案）。
                  // 始终拦默认菜单（加载窗口内也不弹原生菜单）；切换加载窗口
                  // 不开自定义菜单（codex r1 P1-1）：详情回执未到时 chat 仍是
                  // 旧会话，右键会按旧席位发起移除、却按新会话身份刷新——
                  // detailReady 即「chat.id === chatIdRef.current」。
                  event.preventDefault();
                  if (!detailReady || !chat) return;
                  setCardMenu({
                    participantId: participant.id,
                    chatId: chat.id,
                    x: Math.min(event.clientX, window.innerWidth - 150),
                    y: Math.min(event.clientY, window.innerHeight - 90),
                  });
                }}
                className="flex h-44 flex-col rounded-lg border border-[#2a2f3a] bg-[#141821] p-2 text-left hover:border-indigo-400/40"
              >
                <button
                  type="button"
                  onClick={() => openParticipant(participant.id)}
                  className="mb-1 flex items-center gap-1.5 text-left"
                >
                  <VendorBadge
                    vendor={vendors.find((item) => item.id === participant.vendor)}
                    pulse={streaming}
                  />
                  <span className="truncate text-xs font-medium">
                    {participant.label}
                  </span>
                  {participant.effort && (
                    <span className="rounded bg-indigo-500/15 px-1 text-[9px] text-indigo-300">
                      {participant.effort}
                    </span>
                  )}
                  {participant.search && (
                    <span className="rounded bg-emerald-500/15 px-1 text-[9px] text-emerald-300">
                      联网
                    </span>
                  )}
                  {notParticipating && (
                    <span className="ml-auto text-[9px] text-amber-300/80">
                      未参与本轮
                    </span>
                  )}
                  <span
                    className={
                      notParticipating
                        ? "text-[9px] text-gray-500"
                        : "ml-auto text-[9px] text-gray-500"
                    }
                  >
                    {/* 登录态三分支（2026-12-09 问题 1）：ready → attempt 状态；
                        guest（清言纯无凭据，可直接发送）→ attempt 状态否则「游客」；
                        其余 → 未登录。 */}
                    {participant.login_state === "ready"
                      ? attempt?.state || ""
                      : participant.login_state === "guest"
                        ? attempt
                          ? attempt.state
                          : "游客"
                        : "未登录"}
                  </span>
                </button>
                {/* r7-P2：材料不完整（如 MiMo 缺 ph）凭据仍是 ready，但必须
                    重登换材料——按本次 attempt 的错误码补登录入口并隐藏重试。 */}
                {(participant.login_state !== "ready" ||
                  attempt?.error_code === "material_incomplete") && (
                  <button
                    type="button"
                    onClick={() => startLogin(participant.vendor)}
                    className="mb-1 self-start rounded border border-indigo-400/40 px-2 py-0.5 text-[10px] text-indigo-200"
                  >
                    登录
                  </button>
                )}
                <button
                  type="button"
                  onClick={() => openParticipant(participant.id)}
                  className="min-h-0 flex-1 overflow-hidden whitespace-pre-wrap break-words text-left text-[11px] leading-relaxed text-gray-400"
                >
                  {previewText}
                </button>
                <div className="mt-1 flex items-center gap-2">
                  {streaming && (
                    <button
                      type="button"
                      onClick={() => void cancelParticipant(participant.id)}
                      className="text-[10px] text-amber-300"
                    >
                      取消
                    </button>
                  )}
                  {attempt &&
                    // r8-P2：材料不完整且**已重新登录**（login_state=ready，
                    // 材料已被重登替换）→ 恢复重试入口；未重登时只给「登录」。
                    (attempt.error_code !== "material_incomplete" ||
                      participant.login_state === "ready") &&
                    ["error", "needs_login", "cancelled", "interrupted"].includes(
                      attempt.state,
                    ) &&
                    round && (
                      <button
                        type="button"
                        onClick={() => void requestRetry(participant.id, round.id)}
                        className="text-[10px] text-indigo-300"
                      >
                        重试
                      </button>
                    )}
                </div>
              </div>
            );
          })}
        </div>

        {summaryLive !== null && (
          <div className="mt-3 rounded-lg border border-indigo-400/30 bg-[#141821] p-3">
            <div className="mb-1 text-xs font-medium text-indigo-200">
              总结生成中…
            </div>
            {/* 与对话页同一 Markdown 管线（2026-12-09 问题 7）：`##`/表格不再
                以裸文本显示；流式期间 memo 边界沿用，内容不变不重解析。 */}
            <AssistantMarkdown
              content={summaryLive || "…"}
              className="text-[11px] leading-relaxed text-gray-300"
            />
          </div>
        )}

        {chat && chat.summaries.length > 0 && summaryLive === null && (
          <div className="mt-3 rounded-lg border border-[#2a2f3a] bg-[#141821] p-3">
            <div className="mb-1 text-xs font-medium">
              总结（{chat.summaries[chat.summaries.length - 1].template} ·{" "}
              {chat.summaries[chat.summaries.length - 1].summarizer === "paid"
                ? "付费模型"
                : chat.summaries[chat.summaries.length - 1].summarizer}
              ）
            </div>
            <AssistantMarkdown
              content={chat.summaries[chat.summaries.length - 1].content}
              className="text-[11px] leading-relaxed text-gray-300"
            />
            <button
              type="button"
              onClick={() => {
                const content = chat.summaries[chat.summaries.length - 1].content;
                void navigator.clipboard
                  ?.writeText(content)
                  .catch((error) => onError?.(String(error)));
              }}
              className="mt-2 rounded border border-[#2a2f3a] px-2 py-0.5 text-[10px] text-gray-400 hover:bg-[#1a2030]"
            >
              复制总结
            </button>
          </div>
        )}
      </div>

      <div className="border-t border-[#252b36] p-2">
        {detailError && composerReady && (
          // 旧详情仍可用时刷新失败也要给出重试入口（codex r9 P2）：添加席位
          // 后 refresh 失败、名单过旧的情况可见可重试。
          <div className="mb-1 flex items-center gap-2 rounded-lg border border-red-500/30 bg-red-500/10 px-2 py-1 text-[11px] text-red-300">
            <span className="min-w-0 flex-1 truncate">
              刷新失败：{detailError}
            </span>
            <button
              type="button"
              onClick={() => void refresh(chatIdRef.current ?? undefined)}
              className="rounded border border-red-400/40 px-2 py-0.5"
            >
              重试
            </button>
          </div>
        )}
        {detailError && !composerReady ? (
          <div className="flex items-center gap-2 rounded-lg border border-red-500/30 bg-red-500/10 px-2 py-1.5 text-[11px] text-red-300">
            <span className="min-w-0 flex-1 truncate">
              会话加载失败：{detailError}
            </span>
            <button
              type="button"
              onClick={() => void refresh(chatIdRef.current ?? undefined)}
              className="rounded border border-red-400/40 px-2 py-0.5"
            >
              重试
            </button>
          </div>
        ) : (
        <div className="flex items-end gap-2">
          <textarea
            value={input}
            disabled={!composerReady}
            onChange={(event) => {
              const target = chat?.id;
              if (!target) return;
              const value = event.target.value;
              setDrafts((current) => ({ ...current, [target]: value }));
            }}
            onKeyDown={(event) => {
              // Enter 发送（问题 2，Chat.tsx 同款）：无 Shift 且非 IME 组合
              // 时发送；安卓软键盘仍换行（发送走右侧发送钮），外接键盘用
              // Ctrl/⌘+Enter。键盘与按钮走同一 requestSend（同一忙碌检查）。
              if (
                event.key === "Enter" &&
                !event.shiftKey &&
                !event.nativeEvent.isComposing
              ) {
                if (isAndroidDevice() && !(event.ctrlKey || event.metaKey)) return;
                event.preventDefault();
                void requestSend(input.trim());
              }
            }}
            rows={2}
            placeholder={
              composerReady
                ? `输入一次，广播给所有参与者…（${
                    isAndroidDevice()
                      ? "用发送按钮发送"
                      : "Enter 发送，Shift+Enter 换行"
                  }）`
                : "正在加载会话…"
            }
            className="min-h-[44px] flex-1 resize-none rounded-lg border border-[#2a2f3a] bg-[#12151d] px-2 py-1.5 text-sm outline-none focus:border-indigo-400/50 disabled:opacity-50"
          />
          <button
            type="button"
            disabled={!composerReady || sending || hasRunning || !input.trim()}
            onClick={() => void requestSend(input.trim())}
            className="h-10 rounded-lg bg-indigo-500 px-4 text-sm text-white disabled:opacity-40"
          >
            {sending ? "发送中" : "发送"}
          </button>
        </div>
        )}
      </div>

      {active && (
        <div className="absolute inset-0 z-10 flex flex-col bg-[#0f131b]">
          <div className="flex items-center gap-2 border-b border-[#252b36] px-3 py-2">
            <button
              type="button"
              onClick={() => {
                setActiveParticipant(null);
                setEdit(null);
              }}
              className="rounded px-1 text-gray-400 hover:text-gray-200"
            >
              ←
            </button>
            <VendorBadge vendor={activeVendor} pulse={activeStreaming} />
            <div className="min-w-0 truncate text-sm">{active.label}</div>
            <button
              type="button"
              onClick={() => {
                if (!detailReady) return;
                // 与卡片右键菜单共用移除流程（问题 5）：回执身份判据
                // （codex r1 P1-7 / r2 P1 1126）收进 removeParticipantFlow。
                removeParticipantFlow(active.id, active.label, {
                  chatId: chat.id,
                  epoch: viewEpochRef.current,
                  editSeq: editSeqRef.current,
                });
              }}
              className="ml-auto text-[11px] text-red-400"
            >
              移除
            </button>
          </div>

          {edit && (
            <div className="border-b border-[#252b36] bg-[#141821] px-3 py-2 text-[11px]">
              <div className="mb-1 text-gray-500">
                模型 / 档位只影响后续轮次，历史保留
              </div>
              <div className="flex flex-wrap items-center gap-2">
                <select
                  value={edit.model}
                  onChange={(event) => {
                    const model = activeVendor?.models.find(
                      (item) => item.canonical === event.target.value,
                    );
                    setEdit({
                      ...edit,
                      model: event.target.value,
                      effort: model?.default_thinking ?? "",
                      search: edit.search && !!model?.web_search,
                    });
                  }}
                  className="max-w-[240px] rounded border border-[#2a2f3a] bg-[#12151d] px-1 py-0.5"
                >
                  {(activeVendor?.models ?? []).map((model) => (
                    <option key={model.canonical} value={model.canonical}>
                      {model.label}
                    </option>
                  ))}
                </select>
                <select
                  value={edit.effort}
                  onChange={(event) =>
                    setEdit({ ...edit, effort: event.target.value })
                  }
                  className="rounded border border-[#2a2f3a] bg-[#12151d] px-1 py-0.5"
                  aria-label="思考档位"
                  disabled={!(editModelSpec?.thinking_levels.length ?? 0)}
                  title={
                    editModelSpec?.thinking_levels.length
                      ? undefined
                      : "该模型的思考强度不可调"
                  }
                >
                  <option value="">默认档位</option>
                  {(editModelSpec?.thinking_levels ?? []).map((level) => (
                    <option key={level} value={level}>
                      {effortLabel(level)}
                    </option>
                  ))}
                </select>
                <label
                  className={`flex items-center gap-1 ${
                    editModelSpec?.web_search ? "" : "opacity-40"
                  }`}
                >
                  <input
                    type="checkbox"
                    checked={edit.search && !!editModelSpec?.web_search}
                    disabled={!editModelSpec?.web_search}
                    onChange={(event) =>
                      setEdit({ ...edit, search: event.target.checked })
                    }
                  />
                  联网搜索
                </label>
                <input
                  value={edit.label}
                  onChange={(event) =>
                    setEdit({ ...edit, label: event.target.value })
                  }
                  placeholder="备注名"
                  className="w-28 rounded border border-[#2a2f3a] bg-[#12151d] px-1 py-0.5"
                />
                <button
                  type="button"
                  disabled={busy}
                  onClick={() => void saveEdit()}
                  className="rounded bg-indigo-500 px-2 py-0.5 text-white disabled:opacity-40"
                >
                  保存
                </button>
              </div>
            </div>
          )}

          <div className="flex-1 space-y-2 overflow-y-auto px-3 py-2">
            {threadOf(active.id).map((message) => (
              <div
                key={message.id}
                className={`rounded-lg px-2 py-1.5 text-[12px] leading-relaxed ${
                  message.role === "user"
                    ? "ml-8 bg-indigo-500/15 text-indigo-100"
                    : message.role === "error"
                      ? "bg-red-500/10 text-red-300"
                      : "mr-8 bg-[#141821] text-gray-200"
                }`}
              >
                <div className="whitespace-pre-wrap break-words">
                  {message.content}
                </div>
              </div>
            ))}
            {activeLive?.reasoning && (
              <div className="mr-8 rounded-lg bg-[#141821] px-2 py-1.5 text-[11px] leading-relaxed text-gray-500">
                <div className="mb-0.5 text-[10px] text-gray-600">思考过程</div>
                <div className="whitespace-pre-wrap break-words">
                  {activeLive.reasoning}
                </div>
              </div>
            )}
            {activeLive?.text && (
              <div className="mr-8 rounded-lg bg-[#141821] px-2 py-1.5 text-[12px] leading-relaxed text-gray-200">
                <div className="whitespace-pre-wrap break-words">
                  {activeLive.text}
                </div>
              </div>
            )}
            {activeStreaming && !activeLive?.text && (
              <div className="text-[11px] text-gray-500">等待回复…</div>
            )}
          </div>

          {activeStreaming && (
            <div className="border-t border-[#252b36] px-3 py-2">
              <button
                type="button"
                onClick={() => void cancelParticipant(active.id)}
                className="rounded border border-amber-400/40 px-2 py-1 text-[11px] text-amber-300"
              >
                取消该模型
              </button>
            </div>
          )}

          {/* 单席继续对话（2026-12-09 问题 4）：详情页底部输入框，走与广播
              同一 requestSend（participantId 定范围）。禁用服从会话级互斥
              （hasRunning/sending），不只看本席的流式状态。 */}
          <div className="border-t border-[#252b36] p-2">
            <div className="flex items-end gap-2">
              <textarea
                value={activeInput}
                disabled={!detailReady || hasRunning || sending}
                onChange={(event) => {
                  if (!activeDraftKey) return;
                  const value = event.target.value;
                  setDrafts((current) => ({
                    ...current,
                    [activeDraftKey]: value,
                  }));
                }}
                onKeyDown={(event) => {
                  if (
                    event.key === "Enter" &&
                    !event.shiftKey &&
                    !event.nativeEvent.isComposing
                  ) {
                    if (isAndroidDevice() && !(event.ctrlKey || event.metaKey))
                      return;
                    event.preventDefault();
                    void requestSend(activeInput.trim(), active.id);
                  }
                }}
                rows={2}
                placeholder={
                  detailReady
                    ? `继续与 ${active.label} 对话…（${
                        isAndroidDevice()
                          ? "用发送按钮发送"
                          : "Enter 发送，Shift+Enter 换行"
                      }）`
                    : "正在加载会话…"
                }
                className="min-h-[44px] flex-1 resize-none rounded-lg border border-[#2a2f3a] bg-[#12151d] px-2 py-1.5 text-sm outline-none focus:border-indigo-400/50 disabled:opacity-50"
              />
              <button
                type="button"
                disabled={
                  !detailReady || hasRunning || sending || !activeInput.trim()
                }
                onClick={() => void requestSend(activeInput.trim(), active.id)}
                className="h-10 rounded-lg bg-indigo-500 px-4 text-sm text-white disabled:opacity-40"
              >
                {sending ? "发送中" : "发送"}
              </button>
            </div>
          </div>
        </div>
      )}

      {summaryOpen && (
        <div className="absolute inset-0 z-20 flex items-center justify-center bg-black/60 p-4">
          <div className="w-full max-w-sm rounded-xl border border-[#2a2f3a] bg-[#161a22] p-4">
            <div className="mb-2 text-sm font-medium">生成总结</div>
            <label className="mb-1 block text-[11px] text-gray-500">
              总结模型
            </label>
            <select
              value={summarizer}
              onChange={(event) => {
                setSummarizer(event.target.value);
                setSummarizerEffort("");
              }}
              className="mb-2 w-full rounded border border-[#2a2f3a] bg-[#12151d] px-2 py-1 text-sm"
            >
              <option value="paid">当前付费模型</option>
              {paidSummaries.map((model) => (
                <option key={model.value} value={model.value}>
                  {model.label}
                </option>
              ))}
              {freeModels.map((model) => (
                <option key={model.canonical} value={model.canonical}>
                  {model.label}
                </option>
              ))}
            </select>
            {!summarizer.startsWith("paid") && (
              <>
                <label className="mb-2 flex items-center gap-2 text-[11px] text-gray-400">
                  <input
                    type="checkbox"
                    checked={
                      summarizerSearch &&
                      !!freeModels.find((model) => model.canonical === summarizer)
                        ?.web_search
                    }
                    disabled={
                      !freeModels.find((model) => model.canonical === summarizer)
                        ?.web_search
                    }
                    onChange={(event) =>
                      setSummarizerSearch(event.target.checked)
                    }
                  />
                  联网搜索（仅在模型声明支持时可用）
                </label>
                <label className="mb-1 block text-[11px] text-gray-500">
                  思考档位
                </label>
                <select
                  value={summarizerEffort}
                  onChange={(event) => setSummarizerEffort(event.target.value)}
                  className="mb-2 w-full rounded border border-[#2a2f3a] bg-[#12151d] px-2 py-1 text-sm"
                  aria-label="摘要模型思考档位"
                  disabled={
                    !(
                      freeModels.find((model) => model.canonical === summarizer)
                        ?.thinking_levels.length ?? 0
                    )
                  }
                  title={
                    freeModels.find((model) => model.canonical === summarizer)
                      ?.thinking_levels.length
                      ? undefined
                      : "该模型的思考强度不可调"
                  }
                >
                  <option value="">默认档位</option>
                  {(freeModels.find((model) => model.canonical === summarizer)
                    ?.thinking_levels ?? []
                  ).map((level) => (
                    <option key={level} value={level}>
                      {effortLabel(level)}
                    </option>
                  ))}
                </select>
              </>
            )}
            <label className="mb-1 block text-[11px] text-gray-500">模板</label>
            <select
              value={template}
              onChange={(event) => setTemplate(event.target.value)}
              className="mb-3 w-full rounded border border-[#2a2f3a] bg-[#12151d] px-2 py-1 text-sm"
            >
              <option value="standard">标准</option>
              <option value="concise">精简</option>
              <option value="detailed">详尽</option>
              <option value="comparison">对比表</option>
            </select>
            <div className="flex justify-end gap-2">
              <button
                type="button"
                onClick={() => setSummaryOpen(false)}
                className="rounded-md border border-[#2a2f3a] px-3 py-1.5 text-xs"
              >
                取消
              </button>
              <button
                type="button"
                disabled={previewBusy}
                onClick={() => void requestSummary()}
                className="rounded-md bg-indigo-500 px-3 py-1.5 text-xs text-white disabled:opacity-40"
              >
                下一步
              </button>
            </div>
          </div>
        </div>
      )}

      {preview && previewAction && (
        <div className="absolute inset-0 z-30 flex items-center justify-center bg-black/60 p-4">
          <div className="flex max-h-[85%] w-full max-w-md flex-col rounded-xl border border-[#2a2f3a] bg-[#161a22] p-4">
            <div className="mb-2 text-sm font-medium">
              {previewAction.type === "send"
                ? previewAction.participantId
                  ? "确认外发（单席）"
                  : "确认外发（广播）"
                : previewAction.type === "retry"
                  ? "确认重试外发"
                  : "确认总结外发"}
            </div>
            <div className="min-h-0 flex-1 overflow-y-auto text-[11px] leading-relaxed text-gray-400">
              <div className="mb-1 text-gray-500">将发送的问题</div>
              <div className="mb-2 whitespace-pre-wrap break-words rounded bg-[#12151d] p-2 text-gray-200">
                {preview.user_text}
              </div>
              {previewAction.type !== "summary" ? (
                <>
                  <div className="mb-1 text-gray-500">
                    接收方与将收到的历史范围
                  </div>
                  <div className="space-y-1">
                    {preview.participants.map((participant) => (
                      <div
                        key={participant.participant_id}
                        className="rounded border border-[#2a2f3a] px-2 py-1"
                      >
                        <span className="text-gray-200">{participant.label}</span>
                        <span className="ml-1 text-gray-500">
                          {participant.vendor} · {participant.model}
                        </span>
                        <span className="ml-1 text-gray-500">
                          历史 {participant.history_messages} 条 /{" "}
                          {participant.history_chars} 字 → 合计{" "}
                          {participant.projected_chars} 字
                        </span>
                        {/* guest（清言纯无凭据）可直接发送，不标「将失败」；
                            其余未登录仍提示。 */}
                        {participant.login_state !== "ready" &&
                          participant.login_state !== "guest" && (
                            <span className="ml-1 text-amber-300">
                              未登录（将失败）
                            </span>
                          )}
                      </div>
                    ))}
                  </div>
                </>
              ) : (
                <>
                  <div className="mb-1 text-gray-500">总结服务</div>
                  <div className="mb-2 rounded border border-[#2a2f3a] px-2 py-1 text-gray-200">
                    {preview.endpoint_hint ||
                      preview.resolved_summarizer ||
                      preview.summarizer_model}
                    <span className="ml-1 text-[10px] text-gray-500">
                      {preview.resolved_model_label ||
                        preview.summarizer_model}
                    </span>
                  </div>
                  <div className="mb-1 text-gray-500">
                    将拼入的正文与失败标记
                  </div>
                  {(preview.summary_omitted ?? 0) > 0 && (
                    <div className="mb-1 text-[10px] text-amber-300/90">
                      另有 {preview.summary_omitted} 条回答因模型纯文本输入上限未拼入总结
                    </div>
                  )}
                  <div className="space-y-1">
                    {(() => {
                      // r10-P2：成功条目按顺序保留前 (成功数 - 省略数) 条；
                      // 被裁掉的成功条目明确标注，列表与实际外发一致。
                      const omitted = preview.summary_omitted ?? 0;
                      const successIdx: number[] = [];
                      preview.sources.forEach((s, i) => {
                        if (!s.failed) successIdx.push(i);
                      });
                      const keptSuccess = successIdx.length - omitted;
                      const omittedFrom = new Set(successIdx.slice(keptSuccess));
                      return preview.sources.map((source, index) => (
                        <div
                          key={`${source.label}-${index}`}
                          className="rounded border border-[#2a2f3a] px-2 py-1"
                        >
                          <span className="text-gray-200">{source.label}</span>
                          <span className="ml-1 text-gray-500">
                            {source.vendor} · {source.model}
                          </span>
                          <span className="ml-1 text-gray-500">
                            {source.failed
                              ? "未成功（安全失败标记）"
                              : omittedFrom.has(index)
                                ? "因输入上限未拼入总结"
                                : `${source.chars} 字正文`}
                          </span>
                        </div>
                      ));
                    })()}
                  </div>
                </>
              )}
              <p className="mt-2 text-[10px] text-amber-300/80">
                免费产品可能记录 prompt 用于改进服务；请勿发送敏感内容。
              </p>
            </div>
            <div className="mt-3 flex justify-end gap-2">
              <button
                type="button"
                onClick={() => {
                  dismissPreview();
                }}
                className="rounded-md border border-[#2a2f3a] px-3 py-1.5 text-xs"
              >
                取消
              </button>
              <button
                type="button"
                disabled={previewBusy}
                onClick={() => void confirmPreview()}
                className="rounded-md bg-indigo-500 px-3 py-1.5 text-xs text-white disabled:opacity-40"
              >
                {previewBusy ? "发送中…" : "确认并发送"}
              </button>
            </div>
          </div>
        </div>
      )}

      {cardMenu &&
        (() => {
          const participant = chat?.participants.find(
            (item) => item.id === cardMenu.participantId,
          );
          if (!participant) return null;
          return (
            <div
              data-multi-card-menu
              className="fixed z-50 min-w-36 rounded-lg border border-[#2a2f3a] bg-[#141821] py-1 shadow-xl"
              style={{
                left: Math.min(cardMenu.x, window.innerWidth - 150),
                top: Math.min(cardMenu.y, window.innerHeight - 90),
              }}
            >
              <button
                type="button"
                className="block w-full px-3 py-1.5 text-left text-xs text-red-400 transition hover:bg-red-500/10 hover:text-red-300"
                onClick={() => {
                  // 点击时刻再核身份（codex r1 P1-1 / r2 P2）：读**实时**
                  // chatIdRef（不是渲染期 detailReady）——菜单开着时切走了
                  // 会话（详情在途），此刻的 participant 属于旧快照，直接收起。
                  setCardMenu(null);
                  if (chatIdRef.current !== cardMenu.chatId) return;
                  removeParticipantFlow(participant.id, participant.label);
                }}
              >
                移除席位
              </button>
            </div>
          );
        })()}
    </div>
  );
}
