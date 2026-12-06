package ai.rclaw.app

import android.security.keystore.KeyGenParameterSpec
import android.security.keystore.KeyProperties
import android.util.Base64
import java.security.KeyStore
import javax.crypto.Cipher
import javax.crypto.KeyGenerator
import javax.crypto.SecretKey
import javax.crypto.spec.GCMParameterSpec

/**
 * 免费网页模型凭据的 Android 侧加密（设计稿 §20.3 / §21.3）。
 *
 * Android Keystore 里的 AES-256-GCM 密钥只在本应用/本设备可用；密文 = Base64(iv || ct)。
 * 密钥失效（清除数据/恢复出厂）时返回 null，由 Rust 侧按 `needs_login` 处理。
 */
object SecureStore {
    private const val KEYSTORE = "AndroidKeyStore"
    private const val ALIAS = "rclaw-web-credentials-v1"
    private const val TRANSFORMATION = "AES/GCM/NoPadding"
    private const val TAG_BITS = 128

    private fun key(): SecretKey {
        val store = KeyStore.getInstance(KEYSTORE).apply { load(null) }
        (store.getEntry(ALIAS, null) as? KeyStore.SecretKeyEntry)?.let { return it.secretKey }
        val generator = KeyGenerator.getInstance(KeyProperties.KEY_ALGORITHM_AES, KEYSTORE)
        generator.init(
            KeyGenParameterSpec.Builder(
                ALIAS,
                KeyProperties.PURPOSE_ENCRYPT or KeyProperties.PURPOSE_DECRYPT,
            )
                .setBlockModes(KeyProperties.BLOCK_MODE_GCM)
                .setEncryptionPaddings(KeyProperties.ENCRYPTION_PADDING_NONE)
                .setKeySize(256)
                .build(),
        )
        return generator.generateKey()
    }

    /** 加密 UTF-8 字符串，返回 Base64(iv||ct)；失败返回空串。 */
    @JvmStatic
    fun encrypt(plain: String): String {
        return try {
            val cipher = Cipher.getInstance(TRANSFORMATION)
            cipher.init(Cipher.ENCRYPT_MODE, key())
            val ciphertext = cipher.doFinal(plain.toByteArray(Charsets.UTF_8))
            val packed = ByteArray(cipher.iv.size + ciphertext.size)
            System.arraycopy(cipher.iv, 0, packed, 0, cipher.iv.size)
            System.arraycopy(ciphertext, 0, packed, cipher.iv.size, ciphertext.size)
            Base64.encodeToString(packed, Base64.NO_WRAP)
        } catch (error: Throwable) {
            ""
        }
    }

    /**
     * 严格解密（结果文件通道专用，R29-09）：**确认无效**（坏 Base64/长度
     * 非法/AEAD 认证失败）返回 null → 宿主删密文；Keystore/Provider 暂时
     * 不可用**抛出异常** → JNI 层成 Err → 宿主按 Unavailable 保留密文重试。
     * 通用凭据解密接口 [decrypt] 保持原约定不变。
     */
    @JvmStatic
    fun decryptStrict(packed: String): String? {
        val bytes = try {
            Base64.decode(packed, Base64.NO_WRAP)
        } catch (error: IllegalArgumentException) {
            // 只捕获确定的格式异常（R30-09）：解码器自身故障继续上抛。
            return null
        }
        // 最小封包 = 12 字节 IV + 16 字节 GCM 认证标签（R30-09）。
        if (bytes.size <= 28) return null
        val iv = bytes.copyOfRange(0, 12)
        val body = bytes.copyOfRange(12, bytes.size)
        // 取密钥与 init 同一捕获范围（R31-09）：KeyPermanentlyInvalidated 在
        // 两处都可能抛出——都归「确认无效」（null，可终结路径）；其它
        // Keystore/Provider 异常继续上抛（瞬时 → Unavailable 保留密文）。
        val cipher = try {
            val c = Cipher.getInstance(TRANSFORMATION)
            c.init(Cipher.DECRYPT_MODE, key(), GCMParameterSpec(TAG_BITS, iv))
            c
        } catch (error: android.security.keystore.KeyPermanentlyInvalidatedException) {
            return null
        }
        // 密文本体问题（认证失败/长度非法/填充非法）= 确认无效。
        return try {
            String(cipher.doFinal(body), Charsets.UTF_8)
        } catch (error: javax.crypto.AEADBadTagException) {
            null
        } catch (error: javax.crypto.IllegalBlockSizeException) {
            null
        } catch (error: javax.crypto.BadPaddingException) {
            null
        }
    }

    /** 解密 Base64(iv||ct)；任何失败返回 null（调用方按需重新登录）。 */
    @JvmStatic
    fun decrypt(packed: String): String? {
        return try {
            val bytes = Base64.decode(packed, Base64.NO_WRAP)
            if (bytes.size <= 12) return null
            val iv = bytes.copyOfRange(0, 12)
            val body = bytes.copyOfRange(12, bytes.size)
            val cipher = Cipher.getInstance(TRANSFORMATION)
            cipher.init(Cipher.DECRYPT_MODE, key(), GCMParameterSpec(TAG_BITS, iv))
            String(cipher.doFinal(body), Charsets.UTF_8)
        } catch (error: Throwable) {
            null
        }
    }
}
