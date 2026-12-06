package ai.rclaw.app

import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent

/** `:weblogin` 进程回传登录结果（显式广播，exported=false）。 */
class WebLoginReceiver : BroadcastReceiver() {
    override fun onReceive(context: Context?, intent: Intent?) {
        val payload = intent?.getStringExtra("result") ?: return
        try {
            NativeBridge.webLoginResult(payload)
        } catch (_: Throwable) {
        }
    }
}
