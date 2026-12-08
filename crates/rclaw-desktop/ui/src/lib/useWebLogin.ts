import { useCallback, useEffect, useRef, useState } from "react";
import { api } from "./api";

/**
 * 登录窗口轮询控制（§21.5）：单飞 poll、终态停止、卸载撤销。
 *
 * 所有入口共用同一套语义：
 * - `begin` 未结束时重复调用直接忽略（避免同厂商拉起多个轮询）；
 * - 只有 `running` 继续轮询，终态一定停表；
 * - 组件卸载/用户取消会撤销宿主登录会话，避免窗口与提交资格残留。
 */
export function useWebLogin(onReady: () => void) {
  const [active, setActive] = useState(false);
  const [session, setSession] = useState<string | null>(null);
  const [note, setNote] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);

  const sessionRef = useRef<string | null>(null);
  const timerRef = useRef<number | null>(null);
  const pollingRef = useRef(false);
  const startedRef = useRef(false);
  /** 启动代次：取消/卸载后，迟到的 webLoginStart 返回必须立刻撤销。 */
  const generationRef = useRef(0);
  const readyRef = useRef(onReady);
  useEffect(() => {
    readyRef.current = onReady;
  }, [onReady]);

  const stop = useCallback((revoke: boolean) => {
    if (timerRef.current !== null) {
      window.clearInterval(timerRef.current);
      timerRef.current = null;
    }
    const id = sessionRef.current;
    sessionRef.current = null;
    startedRef.current = false;
    generationRef.current += 1;
    setSession(null);
    setActive(false);
    if (revoke && id) {
      void api.webLoginCancel(id).catch(() => undefined);
    }
  }, []);

  const begin = useCallback(
    async (vendor: string) => {
      if (startedRef.current) return;
      startedRef.current = true;
      setActive(true);
      setError(null);
      setNote(null);
      const generation = generationRef.current;
      try {
        const id = await api.webLoginStart(vendor);
        if (generation !== generationRef.current) {
          // 启动期间被取消/卸载：迟到返回的会话立即撤销，不安装定时器。
          void api.webLoginCancel(id).catch(() => undefined);
          return;
        }
        sessionRef.current = id;
        setSession(id);
        const timer = window.setInterval(async () => {
          if (pollingRef.current) return;
          const current = sessionRef.current;
          if (!current) return;
          pollingRef.current = true;
          try {
            const poll = await api.webLoginPoll(current);
            if (sessionRef.current !== current) return;
            if (poll.state === "ready") {
              stop(false);
              readyRef.current();
              return;
            }
            if (poll.state !== "running") {
              stop(false);
              if (poll.error) setError(poll.error);
              return;
            }
            // running 也清掉旧提示：窗口从第三方页回到厂商页且继续等登录时，
            // 上一个「当前窗口：X」不应滞留（评审 ws-r1 P2-02）。
            setNote(poll.error ?? null);
          } catch (reason) {
            if (sessionRef.current === current) {
              // 轮询异常：撤销宿主会话，避免窗口/提交资格在页面停止轮询后残留。
              stop(true);
              setError(String(reason));
            }
          } finally {
            pollingRef.current = false;
          }
        }, 1000);
        timerRef.current = timer;
      } catch (reason) {
        if (generation === generationRef.current) {
          startedRef.current = false;
          setActive(false);
          setError(String(reason));
        }
      }
    },
    [stop],
  );

  // 卸载撤销：窗口与凭据提交资格不能跨页面残留。
  useEffect(() => () => stop(true), [stop]);

  return { active, session, note, error, begin, cancel: () => stop(true) };
}
