import { useEffect, useMemo, useRef, useState } from "react";
import {
  api,
  effortLabel,
  type MultiChatDto,
  type MultiPreviewDto,
  type WebModelDto,
  type WebVendorDto,
} from "../lib/api";
import { useBackClose } from "../lib/backNav";
import { useWebLogin } from "../lib/useWebLogin";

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
  | { type: "send"; text: string; draft: string }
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
}: {
  onClose: () => void;
  onError?: (message: string) => void;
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

  const chatIdRef = useRef<string | null>(null);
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
    const lastRound = detail.rounds[detail.rounds.length - 1];
    if (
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

  const selectChat = async (id: string, options?: { skipLeave?: boolean }) => {
    if (deletedIdsRef.current.has(id)) return;
    if (id === chatIdRef.current) {
      // 同会话重选只刷新详情（R21-10）：推进代次会把在途 send/retry 回执变成
      // 过期，done 永久压在暂存里、按钮停在发送中。
      setListOpen(false);
      await refresh(id);
      return;
    }
    // 删除当前会话后的接替选择不再询问（R25-10）：删除本身已确认并取消在途。
    if (!options?.skipLeave && !leaveCurrent()) return;
    const changed = true;
    viewEpochRef.current += 1;
    requestSeqRef.current += 1;
    chatIdRef.current = id;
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
      setPreview(null);
      setPreviewAction(null);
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
    (async () => {
      try {
        const list = await api.multiChatList();
        if (cancelled) return;
        // 迟到的初始化列表按墓碑过滤（R26-06），并以函数式更新合并：初始化
        // 期间的新建/删除不能被这份旧列表覆盖，也不能把已删会话写回来。
        const visible = list.filter((item) => !deletedIdsRef.current.has(item.id));
        setChats((current) => {
          const merged = new Map(visible.map((item) => [item.id, item]));
          for (const item of current) {
            if (!merged.has(item.id) && !deletedIdsRef.current.has(item.id)) {
              merged.set(item.id, item);
            }
          }
          return Array.from(merged.values());
        });
        let target: MultiChatDto | null = visible[0] ?? null;
        // 只有挂载时的视图代次仍有效、且还没有任何选择时才创建/选中会话。
        const canSelect =
          !cancelled &&
          chatIdRef.current === null &&
          viewEpochRef.current === mountEpoch;
        if (!target && canSelect) {
          try {
            target = await api.multiChatCreate();
          } catch (error) {
            if (!cancelled) onError?.(String(error));
            return;
          }
        }
        if (cancelled || !target) return;
        if (
          chatIdRef.current === null &&
          viewEpochRef.current === mountEpoch &&
          !deletedIdsRef.current.has(target.id)
        ) {
          chatIdRef.current = target.id;
          rememberAttempts(target);
          setChat(target);
        }
        // 创建回执统一核墓碑 + 按 ID 去重插入（R27-10）：列表先到的同 ID 不
        // 重复插入；回执前已被用户删除的会话不复活。
        if (!deletedIdsRef.current.has(target.id)) {
          setChats((current) =>
            current.some((item) => item.id === target!.id)
              ? current
              : [target!, ...current],
          );
        }
      } catch (error) {
        if (!cancelled) onError?.(String(error));
      }
    })();
    return () => {
      cancelled = true;
      const current = chatIdRef.current;
      if (current) void api.multiChatCancel(current);
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  // 流式增量按 attempt_id + kind 分流；其它会话/旧轮次的事件直接丢弃。
  useEffect(() => {
    const unlisten: Array<() => void> = [];
    void api
      .onMultiChatDelta((payload) => {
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
      .then((fn) => unlisten.push(fn));
    void api
      .onMultiChatState((payload) => {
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
      .then((fn) => unlisten.push(fn));
    void api
      .onMultiChatRoundDone((payload) => {
        if (payload.chat_id !== chatIdRef.current) return;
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
        setSending(false);
        void refresh();
      })
      .then((fn) => unlisten.push(fn));
    void api
      .onMultiChatSummaryStarted((payload) => {
        if (payload.chat_id !== chatIdRef.current) return;
        if (!summarizingRef.current) return;
        summaryStreamIdRef.current = payload.summary_id;
      })
      .then((fn) => unlisten.push(fn));
    void api
      .onMultiChatSummaryDelta((payload) => {
        if (payload.chat_id !== chatIdRef.current) return;
        if (!summarizingRef.current) return;
        if (payload.summary_id !== summaryStreamIdRef.current) return;
        setSummaryLive((current) => (current ?? "") + payload.delta);
      })
      .then((fn) => unlisten.push(fn));
    return () => unlisten.forEach((fn) => fn());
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
    const last = chat?.rounds[chat.rounds.length - 1];
    if (
      last &&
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

  // 有在途请求时离开需确认（Android 返回键与按钮同一路径）。
  const requestClose = () => {
    if (sending || summarizing || hasRunning) {
      if (!window.confirm("有进行中的请求，离开将取消本轮广播，确定返回？")) return;
      const id = chatIdRef.current;
      if (id) void api.multiChatCancel(id);
    }
    onClose();
  };
  useBackClose(true, requestClose);
  useBackClose(preview !== null, () => setPreview(null));
  useBackClose(edit !== null, () => setEdit(null));
  useBackClose(summaryOpen, () => setSummaryOpen(false));
  useBackClose(addOpen, () => setAddOpen(false));
  // 面板收起即复位选型（重开时从默认档开始）。
  useEffect(() => {
    if (!addOpen) {
      setPicked(null);
      setAddEffort("");
      setAddSearch(false);
    }
  }, [addOpen]);
  // r4-P2：切会话/新建复位选型——选型只对发起时的会话有效，跨会话保留
  // 会造成「A 会话选的档位被写进 B」的错觉。
  useEffect(() => {
    setPicked(null);
    setAddEffort("");
    setAddSearch(false);
  }, [chat?.id]);
  useBackClose(listOpen, () => setListOpen(false));
  useBackClose(activeParticipant !== null, () => {
    setActiveParticipant(null);
    setEdit(null);
  });

  /** 切换/新建/删除前：有在途请求时确认并取消当前会话。 */
  const leaveCurrent = () => {
    if (!(sending || summarizing || hasRunning)) return true;
    if (!window.confirm("当前对比会话有进行中的请求，切换将取消它，继续？")) {
      return false;
    }
    const current = chatIdRef.current;
    if (current) void api.multiChatCancel(current);
    setSending(false);
    setSummarizing(false);
    summarizingRef.current = false;
    return true;
  };

  const createChat = async () => {
    if (!leaveCurrent()) return;
    // 会话切换统一撤销登录（新建路径不走 selectChat）。
    void login.cancel();
    setBusy(true);
    const scopeChat = chatIdRef.current;
    const scopeEpoch = viewEpochRef.current;
    try {
      const created = await api.multiChatCreate();
      // 创建回执统一核墓碑（R27-10）：等待期间已被删除（列表先到后删除）的
      // 会话既不进列表也不选中。
      if (deletedIdsRef.current.has(created.id)) {
        setListOpen(false);
        return;
      }
      // 等待期间用户已选了别的会话（R22-09）：新会话只进列表，不夺走当前页。
      if (chatIdRef.current !== scopeChat || viewEpochRef.current !== scopeEpoch) {
        setChats((list) =>
          list.some((item) => item.id === created.id) ? list : [created, ...list],
        );
        setListOpen(false);
        return;
      }
      // 新建与换页走同一套复位（R21-10）：旧操作、预览与暂存 done 都不得带入。
      viewEpochRef.current += 1;
      requestSeqRef.current += 1;
      chatIdRef.current = created.id;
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
      setPreview(null);
      setPreviewAction(null);
      setPreviewBusy(false);
    } catch (error) {
      onError?.(String(error));
    } finally {
      setBusy(false);
    }
  };

  const deleteChat = async (id: string) => {
    if (id === chatIdRef.current && !leaveCurrent()) return;
    if (!window.confirm("删除这个对比会话？所有参与者的线程与总结将一并删除。")) return;
    try {
      await api.multiChatDelete(id);
      // 删除墓碑 + 立即从权威镜像移除（R25-10）：迟到的详情回执不能在
      // `applyChat` 里把已删项加回列表；函数式更新也不覆盖并发新增/删除。
      deletedIdsRef.current.add(id);
      chatsRef.current = chatsRef.current.filter((item) => item.id !== id);
      setChats((list) => list.filter((item) => item.id !== id));
      if (chatIdRef.current === id) {
        // 先撤销选择与详情代次（R25-10）：在等待接替会话前，旧详情回执已
        // 不可能通过身份检查，也不会把已删会话重新加回。
        viewEpochRef.current += 1;
        requestSeqRef.current += 1;
        chatIdRef.current = null;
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
          const created = await api.multiChatCreate();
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
          setPreview(null);
          setPreviewAction(null);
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
    setBusy(true);
    try {
      const detail = await api.multiChatAddParticipant(
        target,
        vendorId,
        model,
        effort,
        search,
      );
      applyChat(detail);
      setAddOpen(false);
      setPicked(null);
      setAddEffort("");
      setAddSearch(false);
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

  const requestSend = async (text: string) => {
    const scopeChat = chatIdRef.current;
    // 详情未加载完成时界面仍是旧页（R23-11）：不允许用旧正文给新会话签预览。
    if (!scopeChat || !text.trim() || loadingChatRef.current || chat?.id !== scopeChat) {
      return;
    }
    const scopeEpoch = viewEpochRef.current;
    // 冻结预览时的原始草稿（R25-09）：确认后的清稿只在草稿未被再次编辑时生效。
    const rawDraft = drafts[scopeChat] ?? "";
    try {
      const ticket = await api.multiChatPreview({
        chatId: scopeChat,
        kind: "send",
        text,
      });
      // 预览回执按发起时的页面身份写入（R22-09）：期间切页/换代即丢弃。
      if (chatIdRef.current !== scopeChat || viewEpochRef.current !== scopeEpoch) {
        return;
      }
      setPreviewAction({ type: "send", text, draft: rawDraft });
      setPreview(ticket);
    } catch (error) {
      onError?.(String(error));
    }
  };

  const requestRetry = async (participantId: string, roundId: string) => {
    const scopeChat = chatIdRef.current;
    if (!scopeChat || loadingChatRef.current || chat?.id !== scopeChat) return;
    const scopeEpoch = viewEpochRef.current;
    try {
      const ticket = await api.multiChatPreview({
        chatId: scopeChat,
        kind: "retry",
        roundId,
        participantId,
      });
      if (chatIdRef.current !== scopeChat || viewEpochRef.current !== scopeEpoch) {
        return;
      }
      setPreviewAction({ type: "retry", participantId, roundId });
      setPreview(ticket);
    } catch (error) {
      onError?.(String(error));
    }
  };

  const requestSummary = async () => {
    const scopeChat = chatIdRef.current;
    if (!scopeChat || !latestRound || loadingChatRef.current || chat?.id !== scopeChat) {
      return;
    }
    const scopeEpoch = viewEpochRef.current;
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
      onError?.(String(error));
    }
  };

  const confirmPreview = async () => {
    const id = chatIdRef.current;
    if (!id || !preview || !previewAction) return;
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
        awaitingReceiptRef.current = true;
        pendingDoneRef.current = [];
        const receipt = await api.multiChatSend(
          id,
          previewAction.text,
          preview.preview_id,
        );
        // 受理后按**预览时冻结的原稿**条件清稿（R25-09）：即使已切页也要清
        // 所属会话的旧稿；期间对同一会话的新编辑（原值不同）保留。
        const sentDraft = previewAction.draft;
        setDrafts((current) =>
          current[id] === sentDraft ? { ...current, [id]: "" } : current,
        );
        // 回执属于提交时的页面：期间切走会话/切页一律不碰当前页状态（R19-13/R20-10）。
        // 过期结果直接丢弃——等待位与暂存回执属于新页面，清掉会让新提交永远等不到。
        if (chatIdRef.current !== id || viewEpochRef.current !== submitEpoch) {
          return;
        }
        // 新 round 的增量可能早于 refresh 到达：先登记本轮 id 与 run 身份。
        roundRef.current = receipt.round_id;
        runRef.current = receipt.run_id;
        awaitingReceiptRef.current = false;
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
        awaitingReceiptRef.current = true;
        pendingDoneRef.current = [];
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
        const matchedRetry = pendingDoneRef.current.find(
          (item) =>
            item.chatId === id &&
            item.roundId === retryReceipt.round_id &&
            (item.runId === retryReceipt.run_id || !item.runId),
        );
        pendingDoneRef.current = [];
        if (matchedRetry) {
          setSending(false);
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
      if (chatIdRef.current === id && viewEpochRef.current === scopeEpoch) {
        setPreview(null);
        setPreviewAction(null);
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
      }
      onError?.(String(error));
    } finally {
      // 收尾也按发起时的操作身份（R21-10）：过期调用不得清掉新页面的忙碌态。
      if (chatIdRef.current === id && viewEpochRef.current === scopeEpoch) {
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
    setBusy(true);
    try {
      await api.multiChatUpdateParticipant(
        active.id,
        edit.model,
        edit.effort || null,
        edit.search,
        edit.label.trim() || null,
      );
      setEdit(null);
      await refresh();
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
    <div className="absolute inset-0 z-40 flex flex-col bg-[#0f131b] text-gray-200">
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
          {chat?.title || "多模型对比"}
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
        <div className="max-h-[40%] overflow-y-auto border-b border-[#252b36] bg-[#141821] px-3 py-2">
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
                {item.title}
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
      )}

      {addOpen && (
        <div className="max-h-[45%] overflow-y-auto border-b border-[#252b36] bg-[#141821] px-3 py-2">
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
            const messages = thread.filter(
              (message) => !round || message.round_id === round.id,
            );
            const last = messages[messages.length - 1];
            const chunk = attempt ? live[attempt.id] : undefined;
            const streaming =
              !!attempt &&
              (attempt.state === "running" || attempt.state === "queued");
            const previewText = streaming
              ? chunk?.text || "…"
              : last?.content ||
                (attempt?.error_code
                  ? `失败：${attempt.error_code}`
                  : "等待中…");
            return (
              <div
                key={participant.id}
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
                  <span className="ml-auto text-[9px] text-gray-500">
                    {participant.login_state === "ready"
                      ? attempt?.state || ""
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
            <div className="whitespace-pre-wrap break-words text-[11px] leading-relaxed text-gray-300">
              {summaryLive || "…"}
            </div>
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
            <div className="whitespace-pre-wrap break-words text-[11px] leading-relaxed text-gray-300">
              {chat.summaries[chat.summaries.length - 1].content}
            </div>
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
            rows={2}
            placeholder={
              composerReady ? "输入一次，广播给所有参与者…" : "正在加载会话…"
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
                if (!window.confirm(`从对比中移除「${active.label}」？`)) return;
                void api
                  .multiChatRemoveParticipant(active.id)
                  .then(() => {
                    setActiveParticipant(null);
                    setEdit(null);
                    return refresh();
                  })
                  .catch((error) => onError?.(String(error)));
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
                ? "确认外发（广播）"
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
                        {participant.login_state !== "ready" && (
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
                  setPreview(null);
                  setPreviewAction(null);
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
    </div>
  );
}
