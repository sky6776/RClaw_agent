import { useEffect } from "react";
import { useWebLogin } from "../lib/useWebLogin";

/**
 * 全自动登录窗口（设计稿 §20.5 / §21.5）。
 *
 * 宿主会打开一个「独立可见」的浏览器窗口导航到厂商登录页；用户在里面完成
 * 扫码/短信/验证码即可，本组件只轮询登录结果，不接触任何明文凭据。
 */
export default function WebLoginDialog({
  vendor,
  label,
  onClose,
  onDone,
}: {
  vendor: string;
  label: string;
  onClose: () => void;
  onDone: () => void;
}) {
  const login = useWebLogin(onDone);
  const { note, error } = login;

  useEffect(() => {
    void login.begin(vendor);
    // 只在厂商变化时重新拉起；单飞由 hook 内部保证。
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [vendor]);

  const cancel = () => {
    void login.cancel();
    onClose();
  };

  return (
    <div className="fixed inset-0 z-[60] flex items-center justify-center bg-black/60 p-4">
      <div
        role="dialog"
        aria-modal="true"
        aria-label={`登录 ${label}`}
        className="w-full max-w-sm rounded-xl border border-[#2a2f3a] bg-[#161a22] p-4 text-gray-200 shadow-2xl"
      >
        <div className="mb-2 flex items-center justify-between">
          <div className="text-sm font-medium">登录 {label}</div>
          <button
            type="button"
            onClick={cancel}
            className="rounded px-1 text-gray-400 hover:text-gray-200"
            aria-label="关闭"
          >
            ✕
          </button>
        </div>
        <p className="mb-3 text-xs leading-relaxed text-gray-400">
          已打开独立登录窗口，请在其中完成扫码/短信/验证码。完成后会自动提取登录态并关闭窗口。
        </p>
        {!error && (
          <div className="mb-3 flex items-center gap-2 text-xs text-indigo-300">
            <span className="inline-block h-3 w-3 animate-spin rounded-full border-2 border-indigo-400 border-t-transparent" />
            等待登录…
          </div>
        )}
        {note && (
          <p className="mb-2 break-all text-[11px] text-gray-500">{note}</p>
        )}
        {error && (
          <p className="mb-2 break-all text-[11px] text-red-400">{error}</p>
        )}
        {error && (
          <p className="mb-2 text-[11px] text-gray-500">
            若窗口没有出现，请重试；连续失败时请确认系统 WebView2
            运行时可用（Windows 10/11 通常已自带）。
          </p>
        )}
        <div className="flex justify-end">
          <button
            type="button"
            onClick={cancel}
            className="rounded-md border border-[#2a2f3a] px-3 py-1.5 text-xs text-gray-300 hover:bg-[#1a2030]"
          >
            取消
          </button>
        </div>
      </div>
    </div>
  );
}
