//! 秘密脱敏：把摘要/记忆里的密钥、令牌等敏感串替换为 `[REDACTED]`。
//!
//! 在把
//! 会话历史喂给摘要 LLM 前后、以及写入持久化记忆前，剥离可识别的凭证，避免
//! 密钥被摘要回显或长期留存于 `MEMORY.md`（包括 legacy `[自进化]` 条目）。
//!
//! 零依赖（不引入 `regex`）：所有模式用手写字节扫描实现，只在 UTF-8 字符
//! 边界推进，因此对中文等多字节文本安全。

/// 把文本中可识别的密钥/令牌替换为 `[REDACTED]`。
///
/// 覆盖的常见密钥形态：
/// - OpenAI 风格：`sk-` + ≥20 位 `[A-Za-z0-9_-]`
/// - GitHub PAT：`gh[pousr]_` + ≥20 位 `[A-Za-z0-9_]`
/// - AWS Access Key ID：`AKIA` + 恰好 16 位 `[A-Z0-9]`
/// - HTTP 凭证：Bearer 令牌、Basic Authorization、URL userinfo
/// - `keyword(:|=)value` / `"keyword":"value"` 形式：keyword 命中
///   password/secret/token/api_key/... 且 value ≥8 字节时，替换 value
///
/// - 多端同步的配对码：`rclaw-pair-v1.` + base64url，折行的也整段遮掉
///
/// 不匹配的文本原样返回（含中文）。
pub fn redact_sensitive_text(text: &str) -> String {
    // 配对码先单独遮：它可能被折成几行，而下面的规则（`token: <值>`、`Bearer <值>`）碰到它
    // 只会认到第一行为止。
    let masked = mask_pairing_codes(text);
    let text: &str = &masked;
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if let Some((consumed, replacement)) = match_redaction_at(text, bytes, i) {
            out.push_str(&replacement);
            i += consumed;
        } else {
            // 拷贝一个完整 UTF-8 字符（保持 i 在 char 边界上）。
            let ch = text[i..].chars().next().expect("i 始终在 char 边界上");
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

/// 脱敏 `sh -lc` / `cmd /C` 命令中的凭证。
///
/// 在通用文本规则之外识别 `--token value`、`-ApiKey value`、`/password:value`
/// 等 CLI 形式。CLI 规则只用于命令预览，不影响摘要和持久化记忆中的普通路径文本。
pub fn redact_sensitive_shell_command(text: &str) -> String {
    let dialect = if cfg!(windows) {
        ShellDialect::Cmd
    } else {
        ShellDialect::Posix
    };
    redact_sensitive_shell_command_for(text, dialect)
}

/// 在字节位置 `i`（保证是 char 边界）尝试匹配任一脱敏模式。
///
/// 返回 `(消费的字节数, 替换串)`。所有模式的前缀都是 ASCII，因此 byte 偏移
/// 与 char 偏移在这些前缀段内等价；value/token run 不会跨越 ASCII 空白（空白
/// 均为单字节），故消费量按字节计仍落在 char 边界上。
fn match_redaction_at(text: &str, bytes: &[u8], i: usize) -> Option<(usize, String)> {
    // 1. URL userinfo：保留 scheme 和主机；隐藏 `user:password@` 中的密码，或
    // `token@` 形式的整段凭证。
    if is_boundary_before(bytes, i) && bytes.get(i).is_some_and(u8::is_ascii_alphabetic) {
        let scheme_len = run_len(bytes, i, |b| {
            b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.')
        });
        let authority_start = i + scheme_len + 3;
        if bytes
            .get(i + scheme_len..authority_start)
            .is_some_and(|separator| separator == b"://")
        {
            let authority_len = run_len(bytes, authority_start, |b| {
                !is_ws(b) && !is_quote(b) && !matches!(b, b'/' | b'?' | b'#')
            });
            let authority_end = authority_start + authority_len;
            if let Some(at) = bytes[authority_start..authority_end]
                .iter()
                .position(|&b| b == b'@')
                .map(|offset| authority_start + offset)
            {
                if let Some(colon) = bytes[authority_start..at]
                    .iter()
                    .position(|&b| b == b':')
                    .map(|offset| authority_start + offset)
                {
                    let password_start = colon + 1;
                    if password_start < at {
                        let prefix = &text[i..password_start];
                        return Some((at - i, format!("{prefix}[REDACTED]")));
                    }
                } else if authority_start < at {
                    let prefix = &text[i..authority_start];
                    return Some((at - i, format!("{prefix}[REDACTED]")));
                }
            }
        }
    }

    // 2. HTTP Authorization 头：Basic 凭证没有独立密钥前缀，需连同头名称识别。
    if is_boundary_before(bytes, i) {
        let header_len = if ci_starts_with(bytes, i, b"proxy-authorization") {
            19
        } else if ci_starts_with(bytes, i, b"authorization") {
            13
        } else {
            0
        };
        if header_len > 0 {
            let mut j = i + header_len;
            j += run_len(bytes, j, is_horizontal_ws);
            if bytes.get(j) == Some(&b':') {
                j += 1;
                j += run_len(bytes, j, is_horizontal_ws);
                if ci_starts_with(bytes, j, b"basic") {
                    j += 5;
                    let ws = run_len(bytes, j, is_horizontal_ws);
                    let token_start = j + ws;
                    let token_len = run_len(bytes, token_start, |b| !is_ws(b) && !is_quote(b));
                    if ws > 0 && token_len >= 4 {
                        let prefix = &text[i..token_start];
                        return Some((token_start + token_len - i, format!("{prefix}[REDACTED]")));
                    }
                }
            }
        }
    }

    // 3. Bearer <token>：保留 "Bearer " 前缀，仅替换 token。
    // `$VAR` / `%VAR%` / `${VAR}` / `{var}` 是脚本里的变量引用（shell/cmd/PowerShell/
    // f-string/Jinja），不是凭证本体——误替换会把示例代码教坏（模型读到什么就会
    // patch 回什么），且真实密钥没有以 `$ % {` 开头的形态。
    if is_boundary_before(bytes, i) && ci_starts_with(bytes, i, b"bearer") {
        let after = i + 6;
        let ws = run_len(bytes, after, is_ws);
        let tok_start = after + ws;
        let tok_len = run_len(bytes, tok_start, |b| !is_ws(b) && !is_quote(b));
        let is_var_ref = matches!(bytes.get(tok_start), Some(b'$') | Some(b'%') | Some(b'{'));
        if ws > 0 && tok_len >= 4 && !is_var_ref {
            let prefix = &text[i..tok_start];
            return Some((tok_start + tok_len - i, format!("{prefix}[REDACTED]")));
        }
    }

    // 4. OpenAI：`sk-` + ≥20 位；ElevenLabs：`sk_` + ≥10 位。
    if is_boundary_before(bytes, i) && ci_starts_with(bytes, i, b"sk-") {
        let run = run_len(bytes, i + 3, is_word);
        if run >= 20 {
            return Some((3 + run, "[REDACTED]".to_string()));
        }
    }
    if is_boundary_before(bytes, i) && ci_starts_with(bytes, i, b"sk_") {
        let run = run_len(bytes, i + 3, is_word_under);
        if run >= 10 {
            return Some((3 + run, "[REDACTED]".to_string()));
        }
    }

    // Hindsight API key：`hsk-` + ≥10 位 word 字符。
    if is_boundary_before(bytes, i) && ci_starts_with(bytes, i, b"hsk-") {
        let run = run_len(bytes, i + 4, is_word);
        if run >= 10 {
            return Some((4 + run, "[REDACTED]".to_string()));
        }
    }

    // 5. GitHub PAT：`gh[pousr]_` + ≥20 位 word_under 字符（大小写不敏感前缀）。
    if is_boundary_before(bytes, i)
        && bytes.len() >= i + 4
        && (bytes[i] == b'g' || bytes[i] == b'G')
        && (bytes[i + 1] == b'h' || bytes[i + 1] == b'H')
        && matches!(
            bytes[i + 2],
            b'p' | b'o' | b'u' | b's' | b'r' | b'P' | b'O' | b'U' | b'S' | b'R'
        )
        && bytes[i + 3] == b'_'
    {
        let run = run_len(bytes, i + 4, is_word_under);
        if run >= 20 {
            return Some((4 + run, "[REDACTED]".to_string()));
        }
    }

    // 6. AWS Access Key ID：`AKIA` + 恰好 16 位大写字母/数字（区分大小写）。
    if is_boundary_before(bytes, i) && bytes.len() >= i + 20 && &bytes[i..i + 4] == b"AKIA" {
        let run = run_len(bytes, i + 4, is_upper_or_digit);
        if run >= 16 {
            // 恰好替换 AKIA + 16 = 20 字节；其后多余大写字母单独看不再是合法 key。
            return Some((20, "[REDACTED]".to_string()));
        }
    }

    // 7. keyword(:|=)value / "keyword":"value"：keyword 取最长匹配，
    // value（未加引号时到空白或引号；加引号时到闭合引号）≥8 字节才替换。
    // 值为「变量/表达式形态」时不替换：`$apiKey = $matches[1]`、
    // `api_key = os.environ["ZHIPU_KEY"]` 是代码赋值而非密钥本体——真实密钥是
    // 字面 token（sk-/ghp_/JWT/hex 等），不会以 $ % { 开头，也不含 [ ( 引用语法。
    if is_boundary_before(bytes, i) {
        if let Some(kw_len) = match_keyword(bytes, i) {
            let after_kw = i + kw_len;
            // 关键词后必须不是字母数字（避免 "secret" 命中 "secretive"）。
            if after_kw >= bytes.len() || !bytes[after_kw].is_ascii_alphanumeric() {
                let mut j = after_kw;
                j += run_len(bytes, j, is_ws);
                if j < bytes.len() && is_quote(bytes[j]) {
                    j += 1;
                    j += run_len(bytes, j, is_ws);
                }
                if j < bytes.len() && (bytes[j] == b':' || bytes[j] == b'=') {
                    j += 1;
                    j += run_len(bytes, j, is_ws);
                    let quoted = j < bytes.len() && is_quote(bytes[j]);
                    if quoted {
                        j += 1;
                    }
                    let val_len = run_len(bytes, j, |b| {
                        if quoted {
                            !is_quote(b)
                        } else {
                            !is_ws(b) && !is_quote(b)
                        }
                    });
                    if val_len >= 8 && !looks_like_reference(&bytes[j..j + val_len]) {
                        let prefix = &text[i..j];
                        return Some((j + val_len - i, format!("{prefix}[REDACTED]")));
                    }
                    return None;
                }
            }
        }
    }

    None
}

/// 多端同步配对码的固定前缀（与 `rclaw_sync::pairing::PAIRING_PREFIX` 一致；rclaw-sync
/// 依赖本 crate，所以这里单独写一份，rclaw-sync 的测试核对两边没有走样）。
pub const PAIRING_CODE_PREFIX: &[u8] = b"rclaw-pair-v1.";
/// 正文不是 JSON 对象的「配对码」（示例、残片）按长度猜续行：续行与上一段之间最多隔这么多
/// 字节（`\r\n` 加缩进）。
///
/// 边界（R1 评审 P2）：`BodyShape::Other` 的单行短片段没有「这里开始是配对码」的
/// 可信标志，与普通正文不可区分——只在紧邻前缀/折行时按本文档前缀口径识别；
/// 设计只要求前缀与续行口径，不把任意无前缀片段纳入。
const PAIRING_CODE_WRAP_GAP: usize = 4;
/// 同上：续行至少这么长才算（短词多半是正文）。
const PAIRING_CODE_WRAP_MIN: usize = 16;
/// 一段配对码最多往后找这么远（配对码本身不超过 8 KiB）。
const PAIRING_CODE_SCAN_MAX: usize = 16 * 1024;
/// 前缀后面至少跟着这么多个字符才当成真的配对码（[`contains_pairing_code`]）。正文是
/// `{"s":"<20 位空间 id>","k":"<密钥>"…` 的 base64url，密钥从第 45 个字符起：比这短的
/// （文档里的示例、只打了个开头）不带任何要保密的内容。
const PAIRING_CODE_MIN_BODY: usize = 24;

/// 文本里有没有多端同步的配对码——完整的，或者长到可能带着密钥的残片（折了行的也算）。
///
/// 用户把配对码打进对话里时，运行时靠它在记日志、落会话、交给模型之前把这条消息拦下来；
/// [`redact_sensitive_text`] 管的是事后的遮盖。
pub fn contains_pairing_code(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        // 前缀首字节是 `r`：其余位置不必尝试前缀匹配（R7 P2-04）。
        if bytes[i].eq_ignore_ascii_case(&b'r') && is_boundary_before(bytes, i) {
            if let Some(prefix_end) = prefix_span(text, i) {
                let len = pairing_code_len(text, i, prefix_end);
                let body = bytes[prefix_end..i + len]
                    .iter()
                    .filter(|byte| is_word(**byte))
                    .count();
                if body >= PAIRING_CODE_MIN_BODY {
                    return true;
                }
                i += len.max(1);
                continue;
            }
        }
        i += 1;
    }
    false
}

/// 文件名专用检测（R16–R19）：与配对解析口径一致——先去掉**全部**空白（前缀内部
/// 也适用），且**不要求前置词边界**（`photo<code>.jpg` 这类紧邻字母的码必须命中）。
///
/// 保留连续嵌入与残片检测（长度门槛同正文）。保守拒绝可接受，调用方不得回显
/// 候选内容。
pub fn contains_pairing_code_in_filename(name: &str) -> bool {
    contains_pairing_code(name) || has_embedded_pairing_code(name)
}

/// 任意位置（**不要求前置词边界**）的候选：前缀可含空白，正文达到长度门槛即算。
///
/// 与 [`contains_pairing_code`] 的边界口径互补：`photo<码>.jpg`、旧摘要里的
/// `- [附件] x<码>` 这类紧邻字母的形态必须命中（R16–R19、R6 P0-02）。
fn has_embedded_pairing_code(text: &str) -> bool {
    let bytes = text.as_bytes();
    for i in 0..bytes.len() {
        // 边界候选由 [`contains_pairing_code`] 负责，这里只扫嵌入位置（R7 P2-04）。
        if !text.is_char_boundary(i)
            || !bytes[i].eq_ignore_ascii_case(&b'r')
            || is_boundary_before(bytes, i)
        {
            continue;
        }
        if let Some(prefix_end) = prefix_span(text, i) {
            let len = pairing_code_len(text, i, prefix_end);
            let body = bytes[prefix_end..i + len]
                .iter()
                .filter(|byte| is_word(**byte))
                .count();
            if body >= PAIRING_CODE_MIN_BODY {
                return true;
            }
        }
    }
    false
}

/// 正文里逐个前缀跨度遮盖「不要求词边界」的候选（文件名口径的遮盖）。
fn mask_embedded_pairing_codes(text: &str) -> std::borrow::Cow<'_, str> {
    let bytes = text.as_bytes();
    let mut out: Option<String> = None;
    let mut copied = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        // 边界候选已由 `mask_pairing_codes` 处理，这里只补嵌入形态。
        if text.is_char_boundary(i)
            && bytes[i].eq_ignore_ascii_case(&b'r')
            && !is_boundary_before(bytes, i)
        {
            if let Some(prefix_end) = prefix_span(text, i) {
                let len = pairing_code_len(text, i, prefix_end);
                let body = bytes[prefix_end..i + len]
                    .iter()
                    .filter(|byte| is_word(**byte))
                    .count();
                if body >= PAIRING_CODE_MIN_BODY {
                    let out = out.get_or_insert_with(|| String::with_capacity(text.len()));
                    out.push_str(&text[copied..i]);
                    out.push_str("[REDACTED]");
                    i += len;
                    copied = i;
                    continue;
                }
            }
        }
        i += 1;
    }
    match out {
        Some(mut out) => {
            out.push_str(&text[copied..]);
            std::borrow::Cow::Owned(out)
        }
        None => std::borrow::Cow::Borrowed(text),
    }
}

/// 聊天正文的配对码检查（R3 P0-01，R8 P0-01）：词边界规则 + **任意位置**的
/// 文件名式嵌入候选（含跨行、前缀内部空白、紧邻字母）。
///
/// 附件提示（`[引用媒体] <path>` / `[附件] <name>`）可能被折行，提示与码正文
/// 跨越多行；逐行切片会漏掉它们。这里直接对整个原文做文件名口径扫描——配对解析
/// 本身也是「删除全部空白后解码」，跨行与逐行结果一致。
/// 分类、签票、预检、确认、提交、群发送与重投都用这一口径。
pub fn contains_pairing_code_in_chat_text(text: &str) -> bool {
    contains_pairing_code_in_filename(text)
}

/// 聊天正文的配对码遮盖（R4 P0-02）：先按通用规则遮一遍；附件/引用行里
/// 文件名规则命中的剩余内容整段替换为 `[REDACTED]`（保留缩进/引用标记/行标记）。
///
/// 通用遮盖器按「前缀 + 正文跨度」工作，对「紧邻字母且前缀内部含空白」的文件名码
/// 可能整段匹配不上；这类行按文件名口径判定后直接抹掉行内容，避免旧材料进入请求。
pub fn redact_pairing_codes_in_chat_text(text: &str) -> std::borrow::Cow<'_, str> {
    let masked = mask_pairing_codes(text);
    if !contains_pairing_code_in_chat_text(&masked) {
        return masked;
    }
    let mut out = String::with_capacity(masked.len());
    for line in masked.split_inclusive('\n') {
        let (body, carriage, newline) = match line.strip_suffix('\n') {
            // CRLF 行的 `\r` 单独保留：替换行内容不该顺手改掉换行风格。
            Some(body) => match body.strip_suffix('\r') {
                Some(body) => (body, "\r", "\n"),
                None => (body, "", "\n"),
            },
            None => (line, "", ""),
        };
        // 缩进 + 任意层 `> ` 引用标记之后仍要看到行标记。
        let mut prefix_end = 0usize;
        let mut rest = body.trim_start();
        prefix_end += body.len() - rest.len();
        while let Some(after) = rest.strip_prefix('>') {
            prefix_end += 1;
            let trimmed = after.trim_start();
            prefix_end += after.len() - trimmed.len();
            rest = trimmed;
        }
        let marker = rest
            .starts_with("[附件]")
            .then_some("[附件]")
            .or_else(|| rest.starts_with("[引用媒体]").then_some("[引用媒体]"));
        if let Some(marker) = marker {
            let content = &rest[marker.len()..];
            if contains_pairing_code_in_filename(content) {
                out.push_str(&body[..prefix_end + marker.len()]);
                out.push_str(" [REDACTED]");
                out.push_str(carriage);
                out.push_str(newline);
                continue;
            }
        }
        out.push_str(line);
    }
    std::borrow::Cow::Owned(out)
}

/// 摘要文本的配对码遮盖（R6 P0-02）：聊天正文口径 + **去空白/不要求词边界**的
/// 嵌入候选。
///
/// 旧确定性摘要会把用户/助手摘录包装成 `- …`、`1. …`、`assistant: …`，行标记
/// 不一定在行首；文件名式（前缀内部含空白、紧邻字母）的候选还可能落在任意位置。
/// 这些材料会进入付费摘要 prompt、新 boundary 与摘要镜像，必须按摘要口径遮掉。
pub fn redact_pairing_codes_in_summary(text: &str) -> std::borrow::Cow<'_, str> {
    let masked = redact_pairing_codes_in_chat_text(text);
    if !has_embedded_pairing_code(masked.as_ref()) {
        return masked;
    }
    std::borrow::Cow::Owned(mask_embedded_pairing_codes(masked.as_ref()).into_owned())
}

/// 展示用安全文本（R10 P2-03）：任意文本（模型 id / 标签 / 备注）命中配对码时
/// 替换成固定占位，绝不把原值回显到 UI、错误文案或预览 DTO。
pub fn safe_display_text<'a>(text: &'a str, placeholder: &'a str) -> std::borrow::Cow<'a, str> {
    if contains_pairing_code_in_filename(text) {
        std::borrow::Cow::Borrowed(placeholder)
    } else {
        std::borrow::Cow::Borrowed(text)
    }
}

/// 从 `start` 起按配对解析口径（跳过全部 Unicode 空白）匹配固定前缀，返回前缀
/// 结束的字节位置。配对码解析器在匹配前缀与解码之前会移除全部 `char::is_whitespace`，
/// 检测必须用同一口径，否则带空白的有效码能进配对入口却漏检。
fn prefix_span(text: &str, start: usize) -> Option<usize> {
    if start > text.len() || !text.is_char_boundary(start) {
        return None;
    }
    let mut expected = PAIRING_CODE_PREFIX.iter();
    let mut want = *expected.next()?;
    for (offset, ch) in text[start..].char_indices() {
        if ch.is_whitespace() {
            continue;
        }
        if !ch.is_ascii() || ch.to_ascii_lowercase() as u8 != want.to_ascii_lowercase() {
            return None;
        }
        match expected.next() {
            Some(next) => want = *next,
            None => return Some(start + offset + ch.len_utf8()),
        }
    }
    None
}

/// 前缀之后的正文起点：解析器会移除空白，检测同样跳过（长间隔也成立）。
fn body_start_after_prefix(text: &str, prefix_end: usize) -> usize {
    prefix_end
        + text[prefix_end..]
            .chars()
            .take_while(|ch| ch.is_whitespace())
            .map(char::len_utf8)
            .sum::<usize>()
}

/// 只把配对码换成 `[REDACTED]`，别的不动（[`redact_sensitive_text`] 还会遮掉各种密钥，
/// 用在用户有意交给模型的文本上太宽了）。
pub fn redact_pairing_codes(text: &str) -> std::borrow::Cow<'_, str> {
    mask_pairing_codes(text)
}

/// 把文本里的多端同步配对码换成 `[REDACTED]`。配对码等同于全部同步数据的钥匙
/// （docs/multi-device-sync.md §11.2），不该留在工具结果、摘要、记忆和日志里。
fn mask_pairing_codes(text: &str) -> std::borrow::Cow<'_, str> {
    let bytes = text.as_bytes();
    let mut out: Option<String> = None;
    let mut copied = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        // 遮盖比检测更宽：紧邻字母的文件名码（`xrclaw-pair-v1.…`）正文规则因词边界
        // 跳过，但历史/日志里仍必须遮掉（R3 P2-01）。嵌入候选只有达到正文门槛才遮
        //（短片段留给普通正文；附件行由 `redact_pairing_codes_in_chat_text` 处理，
        // R4 P2-02）。
        // 前缀首字节是 `r`：其余位置不必尝试前缀匹配（R7 P2-04）。嵌入候选
        // （紧邻字母、前缀内部含空白）同样在这里识别，只有达到正文门槛才遮
        //（R7 P0-01：边界/嵌入/通用脱敏共用同一跨度判定）。
        let boundary = is_boundary_before(bytes, i);
        if bytes[i].eq_ignore_ascii_case(&b'r') {
            if let Some(prefix_end) = prefix_span(text, i) {
                let len = pairing_code_len(text, i, prefix_end);
                let body = bytes[prefix_end..i + len]
                    .iter()
                    .filter(|byte| is_word(**byte))
                    .count();
                if boundary || body >= PAIRING_CODE_MIN_BODY {
                    let out = out.get_or_insert_with(|| String::with_capacity(text.len()));
                    out.push_str(&text[copied..i]);
                    out.push_str("[REDACTED]");
                    i += len;
                    copied = i;
                    continue;
                }
            }
        }
        i += 1;
    }
    match out {
        Some(mut out) => {
            out.push_str(&text[copied..]);
            std::borrow::Cow::Owned(out)
        }
        None => std::borrow::Cow::Borrowed(text),
    }
}

/// `start` 处（前缀的第一个字节）的配对码占多少字节，折行的续行也算进去。
///
/// 配对码正文是 JSON 值的 base64url（解析器接受对象 `{…}`，serde 也接受序列
/// `[…]`）：边读边解，值闭合的地方就是配对码结束的地方。结束之前，断行、缩进、
/// 引用符（`> `）后面接着的字符都还是它的一部分，哪怕最后一行只剩几个字符；
/// 结束之后的内容一个字节也不多遮。正文不是这个形状（示例、残片）时退回按长度猜：
/// 隔着一小段空白、紧跟着的长串同类字符才算续行。
///
/// R5 P2-01：跨空白时先记为**暂定**跨度，只有后续解码确认了合法 JSON 根形态
/// （`{`/`[`）才提交；否则返回暂定点之前的长度，避免「前缀 + 长空白 + 普通长词」
/// 被累计进正文门槛。
/// `[from, to)` 内最早的可识别前缀起点（含嵌在词段内部、以 `-`/`_` 为前置边界的
/// 起点，R7 P0-01）。`from` 允许等于候选自身起点：正文紧跟着另一张码的前缀时，
/// 当前候选应在零正文处截断。
fn first_prefix_start_in(text: &str, from: usize, to: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let to = to.min(bytes.len());
    let mut k = from;
    while k < to {
        if text.is_char_boundary(k)
            && bytes[k].eq_ignore_ascii_case(&b'r')
            && prefix_span(text, k).is_some()
        {
            return Some(k);
        }
        k += 1;
    }
    None
}

fn pairing_code_len(text: &str, start: usize, body_start: usize) -> usize {
    let bytes = text.as_bytes();
    let first_start = body_start_after_prefix(text, body_start);
    let mut end = first_start;
    // 已确认跨度（含闭合值）与暂定起点：前缀后隔了空白时，首个词段先按暂定处理。
    let mut committed_end = first_start;
    let mut pending_start: Option<usize> = (first_start > body_start).then_some(first_start);
    // 紧贴前缀的首段按既有残片口径计入（R5 P2-01）；只有隔空白的首段才需要形态确认。
    let attached_first = first_start == body_start;
    // 正文不是 JSON（示例、残片）时的旧「短间隔长续段」遮盖分支（R6 P2-01）。
    let mut legacy_wrap = false;
    let mut body = PairingBody::default();
    loop {
        let run_start = end;
        let full_run = run_len(bytes, end, is_word);
        // R7 P0-01：续段内部可再出现一张新码的前缀起点（`-`/`_` 之后也是词边界，
        // 但属于同一词段）。当前候选必须在那个起点截断，把第二个候选交回外层；
        // 否则外层会按跨度跳过它，检测与遮盖都漏掉后半张码。
        let cut = first_prefix_start_in(text, run_start, run_start + full_run);
        let run = cut.map(|k| k - run_start).unwrap_or(full_run);
        body.feed(&bytes[end..end + run]);
        end += run;
        if attached_first && run_start == first_start {
            committed_end = end;
        }
        if legacy_wrap {
            committed_end = end;
        }
        match body.shape {
            BodyShape::Open => {
                committed_end = end;
                pending_start = None;
            }
            BodyShape::Closed => {
                committed_end = end;
                pending_start = None;
                break;
            }
            // 解出明确的非 JSON 值首字节：先按旧残片规则看是否还有短间隔长续段。
            BodyShape::Other => {}
            BodyShape::Unknown => {}
        }
        if cut.is_some() {
            break;
        }
        if end.saturating_sub(start) > PAIRING_CODE_SCAN_MAX {
            break;
        }
        // 解析配对码时空白都会被去掉（`char::is_whitespace`），这里按同样的口径跳过。
        let gap: usize = text[end..]
            .chars()
            .take_while(|c| c.is_whitespace() || *c == '>')
            .map(char::len_utf8)
            .sum();
        let next = run_len(bytes, end + gap, is_word);
        let within_scan = end.saturating_sub(start) + gap <= PAIRING_CODE_SCAN_MAX;
        // R6 P0-01：跨空白前若下一个词段本身就是一张新配对码的前缀，绝不能把它
        // 并进当前候选（否则外层会跳过对它的独立检查）。前缀里的 `.` 不可能出现在
        // base64url 正文里，所以这个边界对合法码也成立。
        let next_is_prefix = next > 0 && prefix_span(text, end + gap).is_some();
        let wrapped = match body.shape {
            // 配对解析在解码前移除**全部**空白：正文中间的任意长度空白都必须
            // 继续视为同一段（只受总扫描上限约束），否则可构造长空白绕过检测。
            BodyShape::Open => gap > 0 && within_scan && next > 0 && !next_is_prefix,
            // 还没解出首字节：跨过空白后只有能解出 `{`/`[`（允许 JSON 前导空白）
            // 才继续；无法判定（只解出空白/不足一字节）先记为暂定。
            BodyShape::Unknown => {
                gap > 0
                    && within_scan
                    && next > 0
                    && !next_is_prefix
                    && unknown_continues_json_object(&body, &bytes[end + gap..end + gap + next])
            }
            // 旧残片规则：短间隔 + 长续段才按长度猜；进入后沿用同一跨度。
            BodyShape::Other | BodyShape::Closed => {
                gap > 0
                    && gap <= PAIRING_CODE_WRAP_GAP
                    && next >= PAIRING_CODE_WRAP_MIN
                    && within_scan
                    && !next_is_prefix
            }
        };
        if !wrapped {
            break;
        }
        if body.shape == BodyShape::Other
            && !attached_first
            && !legacy_wrap
            && pending_start.is_some()
        {
            // R7 P2-01：隔空白且尚未确认 JSON 根的首词保持暂定语义——不能因为
            // 后面又跟着一个长词就把它计入正文门槛（「前缀 + 普通长词 + 普通长词」）。
            break;
        }
        if body.shape == BodyShape::Other {
            // R6 P2-01：进入旧残片分支即确认此前（含暂定）跨度都按长度遮盖；
            // 之后再遇 Other 时逐段提交（恢复旧实现的可达性）。
            committed_end = end;
            pending_start = None;
            legacy_wrap = true;
        } else if body.shape == BodyShape::Unknown && pending_start.is_none() {
            // 只回滚**尚未承诺**的字节：当前段已提交（紧贴前缀的首段），
            // 暂定起点从下一段开始（R6 P2-01）。
            pending_start = Some(end);
        }
        end += gap;
    }
    pending_start.unwrap_or(committed_end) - start
}

#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum BodyShape {
    /// 还没解出第一个字节。
    #[default]
    Unknown,
    /// 是一个还没闭合的 JSON 对象。
    Open,
    /// 对象闭合了：配对码到此为止。
    Closed,
    /// 不是 JSON 对象。
    Other,
}

/// 边读配对码的正文边解 base64url，跟踪解出来的 JSON 对象闭合了没有。
#[derive(Default)]
struct PairingBody {
    shape: BodyShape,
    /// 还没凑满一个字节的位。
    bits: u32,
    bit_count: u32,
    /// 没闭合的 `{` / `[` 层数。
    depth: u32,
    /// 根形态字节（`{` 或 `[`），用于根后首个非空白字节的语法校验。
    root: u8,
    /// 根后首个非空白字节已校验（R8 P2-01）：普通文本偶然解出 `{`/`[` 后，
    /// 下一个字节明显不符合 JSON 语法就停止承诺跨度。
    evidence_checked: bool,
    in_string: bool,
    escaped: bool,
}

/// base64url 字符 → 6 位值（`is_word` 之外一律按 `_`=63 处理，与 feed 一致）。
fn sextet(c: u8) -> u32 {
    match c {
        b'A'..=b'Z' => u32::from(c - b'A'),
        b'a'..=b'z' => u32::from(c - b'a') + 26,
        b'0'..=b'9' => u32::from(c - b'0') + 52,
        b'-' => 62,
        _ => 63,
    }
}

/// `Unknown` 状态下跨过长空白后，下一段是否仍可能是同一个 JSON 值。
///
/// 用当前未满字节的位继续解码，跳过 JSON 前导空白：
/// - 解出 `{` / `[`（对象或序列根形态）→ 判定为同一张码，继续；
/// - 解出明确的其余字节 → 截断；
/// - 整段只解出 JSON 空白、或还没凑满一个字节（无法判定）→ **暂定继续**：
///   合法配对码可以把前导空白/首字节拆到多个短段里（R4 P0-01），
///   只要后续段最终解出 `{`/`[` 就仍是同一张码。误判由 24 字符正文门槛兜底，
///   「前缀 + 长空白 + 普通长单词」会在第一个字母处截断。
fn unknown_continues_json_object(body: &PairingBody, next: &[u8]) -> bool {
    let mut bits = body.bits;
    let mut bit_count = body.bit_count;
    for &c in next {
        bits = (bits << 6) | sextet(c);
        bit_count += 6;
        if bit_count >= 8 {
            bit_count -= 8;
            let byte = (bits >> bit_count) as u8;
            bits &= (1 << bit_count) - 1;
            match byte {
                b' ' | b'\t' | b'\r' | b'\n' => continue,
                b'{' | b'[' => return true,
                _ => return false,
            }
        }
    }
    true
}

impl PairingBody {
    /// 喂进一串 base64url 字符（调用方保证都是 `is_word` 的字符）。
    fn feed(&mut self, chars: &[u8]) {
        for &c in chars {
            self.bits = (self.bits << 6) | sextet(c);
            self.bit_count += 6;
            if self.bit_count >= 8 {
                self.bit_count -= 8;
                let byte = (self.bits >> self.bit_count) as u8;
                self.bits &= (1 << self.bit_count) - 1;
                self.push(byte);
            }
        }
    }

    fn push(&mut self, byte: u8) {
        match self.shape {
            BodyShape::Unknown => match byte {
                // 解析器把正文解成 `PairingCode` 结构体：serde 派生反序列化既接受
                // 对象 `{…}` 也接受序列 `[…]`（visit_seq），两种都是合法根形态。
                b'{' | b'[' => {
                    self.depth = 1;
                    self.root = byte;
                    self.evidence_checked = false;
                    self.shape = BodyShape::Open;
                }
                // 配对解析允许 JSON 前导空白（R3 P2-02）：解码出的空白不改变
                // 「首字节还没确定」的状态。
                b' ' | b'\t' | b'\r' | b'\n' => {}
                _ => self.shape = BodyShape::Other,
            },
            BodyShape::Open if self.in_string => {
                if self.escaped {
                    self.escaped = false;
                } else if byte == b'\\' {
                    self.escaped = true;
                } else if byte == b'"' {
                    self.in_string = false;
                }
            }
            BodyShape::Open => {
                // R8 P2-01：根后首个非空白字节必须符合该根形态的 JSON 语法；普通
                // 文本偶然解出 `{`/`[` 后，下一个字符明显非法就停止承诺跨度。
                if !self.evidence_checked && !byte.is_ascii_whitespace() {
                    let valid = match self.root {
                        b'{' => matches!(byte, b'"' | b'}'),
                        b'[' => matches!(
                            byte,
                            b'"' | b'{' | b'[' | b']' | b'-' | b'0'..=b'9' | b't' | b'f' | b'n'
                        ),
                        _ => false,
                    };
                    if !valid {
                        self.shape = BodyShape::Other;
                        return;
                    }
                    self.evidence_checked = true;
                }
                match byte {
                    b'"' => self.in_string = true,
                    b'{' | b'[' => self.depth += 1,
                    b'}' | b']' => {
                        self.depth -= 1;
                        if self.depth == 0 {
                            self.shape = BodyShape::Closed;
                        }
                    }
                    _ => {}
                }
            }
            BodyShape::Closed | BodyShape::Other => {}
        }
    }
}

/// 值是否为变量/表达式引用形态（非字面密钥）。
fn looks_like_reference(value: &[u8]) -> bool {
    let starts_variable = matches!(value.first(), Some(b'$') | Some(b'%') | Some(b'{'));
    starts_variable || value.iter().any(|b| matches!(b, b'[' | b']' | b'(' | b')'))
}

/// `i` 位置的前一个字节是否为「词边界」（非 ASCII 字母数字）。
///
/// 对中文等多字节字符：其 UTF-8 续接字节 ≥0x80，落在 `!is_ascii_alphanumeric`
/// 分支，因此中文后接英文关键词仍视为边界——符合直觉（"密钥是 password=..." 里
/// 的 "password" 前是中文，应被识别）。
fn is_boundary_before(bytes: &[u8], i: usize) -> bool {
    i == 0 || !bytes[i - 1].is_ascii_alphanumeric()
}

#[derive(Clone, Copy)]
enum SensitiveCliValue {
    NextWord,
    Inline {
        start: usize,
        end: usize,
        assignment: bool,
    },
}

#[derive(Clone, Copy)]
enum ShellDialect {
    Posix,
    Cmd,
}

fn redact_sensitive_shell_command_for(text: &str, dialect: ShellDialect) -> String {
    redact_sensitive_text(&redact_sensitive_cli_flags(text, dialect))
}

/// 只在 shell command 上运行的 CLI 参数脱敏器。值按完整 shell word 替换，避免
/// 转义空格或转义引号导致只隐藏前半段。
fn redact_sensitive_cli_flags(text: &str, dialect: ShellDialect) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut copied_until = 0usize;
    let mut i = 0usize;
    let mut cmd_command_start = true;
    let mut cmd_set_pending = false;

    while i < bytes.len() {
        if is_ws(bytes[i]) {
            if matches!(dialect, ShellDialect::Cmd) && matches!(bytes[i], b'\r' | b'\n') {
                cmd_command_start = true;
                cmd_set_pending = false;
            }
            i += 1;
            continue;
        }
        if is_shell_operator(bytes[i], dialect) {
            if matches!(dialect, ShellDialect::Cmd) {
                cmd_command_start = !matches!(bytes[i], b'<' | b'>');
                cmd_set_pending = false;
            }
            i += 1;
            continue;
        }

        let word_end = shell_word_end(bytes, i, dialect);
        let starts_cmd_set = matches!(dialect, ShellDialect::Cmd)
            && cmd_command_start
            && is_cmd_set_word(&bytes[i..word_end]);
        let flag = sensitive_cli_value(&bytes[i..word_end]);
        match flag {
            Some(SensitiveCliValue::Inline {
                start,
                mut end,
                assignment,
            }) => {
                let value_start = i + start;
                if matches!(dialect, ShellDialect::Cmd)
                    && cmd_set_pending
                    && assignment
                    && !has_matching_outer_quotes(&bytes[i..word_end])
                {
                    end = cmd_unquoted_set_value_end(bytes, value_start) - i;
                }
                let value_end = i + end;
                if value_start < value_end {
                    out.push_str(&text[copied_until..value_start]);
                    out.push_str("[REDACTED]");
                    copied_until = value_end;
                    i = value_end.max(word_end);
                } else {
                    i = word_end;
                }
            }
            Some(SensitiveCliValue::NextWord) => {
                let value_start = skip_shell_value_separators(bytes, word_end, dialect);

                if value_start < bytes.len()
                    && !is_ws(bytes[value_start])
                    && !is_shell_operator(bytes[value_start], dialect)
                {
                    let value_end = shell_word_end(bytes, value_start, dialect);
                    let (redact_start, redact_end) =
                        matching_quote_contents(bytes, value_start, value_end);
                    out.push_str(&text[copied_until..redact_start]);
                    out.push_str("[REDACTED]");
                    copied_until = redact_end;
                    i = value_end;
                } else {
                    i = word_end;
                }
            }
            _ => i = word_end,
        }

        if matches!(dialect, ShellDialect::Cmd) {
            cmd_set_pending = starts_cmd_set;
            cmd_command_start = false;
        }
    }

    out.push_str(&text[copied_until..]);
    out
}

fn skip_shell_value_separators(bytes: &[u8], start: usize, dialect: ShellDialect) -> usize {
    let mut i = start;
    loop {
        while i < bytes.len() && is_horizontal_ws(bytes[i]) {
            i += 1;
        }

        let continuation_end = match dialect {
            ShellDialect::Posix
                if bytes.get(i) == Some(&b'\\') && bytes.get(i + 1) == Some(&b'\n') =>
            {
                Some(i + 2)
            }
            ShellDialect::Cmd
                if bytes.get(i) == Some(&b'^') && bytes.get(i + 1) == Some(&b'\n') =>
            {
                Some(i + 2)
            }
            ShellDialect::Cmd
                if bytes.get(i) == Some(&b'^')
                    && bytes.get(i + 1) == Some(&b'\r')
                    && bytes.get(i + 2) == Some(&b'\n') =>
            {
                Some(i + 3)
            }
            _ => None,
        };
        if let Some(end) = continuation_end {
            i = end;
        } else {
            return i;
        }
    }
}

/// 返回敏感 CLI 参数、环境变量赋值或 header 的值位置：独立的下一 shell word，
/// 或当前 word 中 `=` / `:` 后的字节偏移。参数名比较忽略大小写、连字符和下划线。
fn sensitive_cli_value(word: &[u8]) -> Option<SensitiveCliValue> {
    let (content_start, content_end) = matching_quote_contents(word, 0, word.len());
    let content = &word[content_start..content_end];
    let (relative_name_start, is_cli_flag) = if content.starts_with(b"--") {
        (2, true)
    } else if matches!(content.first(), Some(b'-' | b'/')) {
        (1, true)
    } else {
        (0, false)
    };
    let name_start = content_start + relative_name_start;

    let mut name_end = name_start;
    while name_end < content_end
        && (word[name_end].is_ascii_alphanumeric() || matches!(word[name_end], b'-' | b'_'))
    {
        name_end += 1;
    }
    if name_end == name_start || !is_sensitive_cli_name(&word[name_start..name_end]) {
        return None;
    }

    if is_cli_flag && name_end == content_end {
        Some(SensitiveCliValue::NextWord)
    } else if name_end < content_end && matches!(word[name_end], b'=' | b':') {
        let separator = word[name_end];
        let mut value_start = name_end + 1;
        while value_start < content_end && is_horizontal_ws(word[value_start]) {
            value_start += 1;
        }
        let (start, end) = matching_quote_contents(word, value_start, content_end);
        Some(SensitiveCliValue::Inline {
            start,
            end,
            assignment: !is_cli_flag && separator == b'=',
        })
    } else {
        None
    }
}

fn matching_quote_contents(bytes: &[u8], start: usize, end: usize) -> (usize, usize) {
    if end > start + 1 && matches!(bytes[start], b'\'' | b'"') && bytes[end - 1] == bytes[start] {
        (start + 1, end - 1)
    } else {
        (start, end)
    }
}

fn has_matching_outer_quotes(word: &[u8]) -> bool {
    word.len() > 1 && matches!(word[0], b'\'' | b'"') && word[word.len() - 1] == word[0]
}

fn is_cmd_set_word(word: &[u8]) -> bool {
    word.strip_prefix(b"@")
        .unwrap_or(word)
        .eq_ignore_ascii_case(b"set")
}

/// 未使用 `set "NAME=value"` 形式时，cmd 会把命令运算符之前的空格也视为
/// 环境变量值的一部分；因此需要越过普通 shell word 的边界完整脱敏。
fn cmd_unquoted_set_value_end(bytes: &[u8], start: usize) -> usize {
    let mut i = start;
    let mut quoted = false;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'"' {
            quoted = !quoted;
            i += 1;
        } else if !quoted && b == b'^' && i + 1 < bytes.len() {
            i = cmd_caret_escape_end(bytes, i);
        } else if !quoted && (matches!(b, b'\r' | b'\n') || is_cmd_shell_operator(b)) {
            break;
        } else {
            i += 1;
        }
    }
    while i > start && is_horizontal_ws(bytes[i - 1]) {
        i -= 1;
    }
    i
}

fn is_sensitive_cli_name(name: &[u8]) -> bool {
    const NAMES: &[&[u8]] = &[
        b"refreshtoken",
        b"accesstoken",
        b"privatekey",
        b"secretkey",
        b"accesskey",
        b"password",
        b"authtoken",
        b"apikey",
        b"passwd",
        b"secret",
        b"token",
    ];

    if NAMES.iter().any(|expected| {
        name.iter()
            .filter(|&&b| !matches!(b, b'-' | b'_'))
            .map(u8::to_ascii_lowercase)
            .eq(expected.iter().copied())
    }) {
        return true;
    }

    let mut previous = None;
    for component in name
        .split(|b| matches!(b, b'-' | b'_'))
        .filter(|component| !component.is_empty())
    {
        if matches_ci(
            component,
            &[
                b"token",
                b"secret",
                b"password",
                b"passwd",
                b"credential",
                b"credentials",
            ],
        ) {
            return true;
        }
        if component.eq_ignore_ascii_case(b"key")
            && previous.is_some_and(|p| {
                matches_ci(
                    p,
                    &[
                        b"api",
                        b"access",
                        b"private",
                        b"secret",
                        b"client",
                        b"auth",
                        b"signing",
                        b"encryption",
                        b"ssh",
                    ],
                )
            })
        {
            return true;
        }
        previous = Some(component);
    }
    false
}

fn matches_ci(value: &[u8], candidates: &[&[u8]]) -> bool {
    candidates
        .iter()
        .any(|candidate| value.eq_ignore_ascii_case(candidate))
}

fn shell_word_end(bytes: &[u8], start: usize, dialect: ShellDialect) -> usize {
    match dialect {
        ShellDialect::Posix => posix_shell_word_end(bytes, start),
        ShellDialect::Cmd => cmd_shell_word_end(bytes, start),
    }
}

/// POSIX `sh` word：反斜杠仅在非单引号上下文转义；`$()`、`${}` 与反引号替换
/// 整体属于当前 word，内部空白和运算符不能提前结束凭证值。
fn posix_shell_word_end(bytes: &[u8], start: usize) -> usize {
    let mut i = start;
    let mut quote = None;

    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if q != b'\'' && b == b'\\' && i + 1 < bytes.len() {
                i += 2;
            } else if b == q {
                quote = None;
                i += 1;
            } else if q == b'"' && b == b'`' {
                i = posix_backtick_end(bytes, i);
            } else if q == b'"' && b == b'$' && bytes.get(i + 1) == Some(&b'(') {
                i = posix_command_substitution_end(bytes, i + 1);
            } else if q == b'"' && b == b'$' && bytes.get(i + 1) == Some(&b'{') {
                i = posix_parameter_expansion_end(bytes, i + 1);
            } else {
                i += 1;
            }
        } else if matches!(b, b'\'' | b'"') {
            quote = Some(b);
            i += 1;
        } else if b == b'\\' && i + 1 < bytes.len() {
            i += 2;
        } else if b == b'`' {
            i = posix_backtick_end(bytes, i);
        } else if b == b'$' && bytes.get(i + 1) == Some(&b'(') {
            i = posix_command_substitution_end(bytes, i + 1);
        } else if b == b'$' && bytes.get(i + 1) == Some(&b'{') {
            i = posix_parameter_expansion_end(bytes, i + 1);
        } else if is_ws(b) || is_posix_shell_operator(b) {
            break;
        } else {
            i += 1;
        }
    }

    i
}

/// `open` 指向 `$(` 的左括号；返回匹配右括号之后的位置。未闭合时保守地消费到结尾。
fn posix_command_substitution_end(bytes: &[u8], open: usize) -> usize {
    let mut i = open + 1;
    let mut depth = 1usize;
    let mut quote = None;

    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if q != b'\'' && b == b'\\' && i + 1 < bytes.len() {
                i += 2;
            } else if b == q {
                quote = None;
                i += 1;
            } else if q == b'"' && b == b'`' {
                i = posix_backtick_end(bytes, i);
            } else if q == b'"' && b == b'$' && bytes.get(i + 1) == Some(&b'{') {
                i = posix_parameter_expansion_end(bytes, i + 1);
            } else {
                i += 1;
            }
        } else if matches!(b, b'\'' | b'"') {
            quote = Some(b);
            i += 1;
        } else if b == b'\\' && i + 1 < bytes.len() {
            i += 2;
        } else if b == b'`' {
            i = posix_backtick_end(bytes, i);
        } else if b == b'$' && bytes.get(i + 1) == Some(&b'{') {
            i = posix_parameter_expansion_end(bytes, i + 1);
        } else if b == b'(' {
            depth += 1;
            i += 1;
        } else if b == b')' {
            depth -= 1;
            i += 1;
            if depth == 0 {
                return i;
            }
        } else {
            i += 1;
        }
    }

    bytes.len()
}

/// `open` 指向 `${` 的左花括号；参数展开中的空白、运算符和嵌套替换都属于
/// 当前 shell word。未闭合时保守地消费到结尾。
fn posix_parameter_expansion_end(bytes: &[u8], open: usize) -> usize {
    let mut i = open + 1;
    let mut depth = 1usize;
    let mut quote = None;

    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if q != b'\'' && b == b'\\' && i + 1 < bytes.len() {
                i += 2;
            } else if b == q {
                quote = None;
                i += 1;
            } else if q == b'"' && b == b'`' {
                i = posix_backtick_end(bytes, i);
            } else if q == b'"' && b == b'$' && bytes.get(i + 1) == Some(&b'(') {
                i = posix_command_substitution_end(bytes, i + 1);
            } else if q == b'"' && b == b'$' && bytes.get(i + 1) == Some(&b'{') {
                depth += 1;
                i += 2;
            } else if b == b'}' && depth > 1 {
                depth -= 1;
                i += 1;
            } else {
                i += 1;
            }
        } else if matches!(b, b'\'' | b'"') {
            quote = Some(b);
            i += 1;
        } else if b == b'\\' && i + 1 < bytes.len() {
            i += 2;
        } else if b == b'`' {
            i = posix_backtick_end(bytes, i);
        } else if b == b'$' && bytes.get(i + 1) == Some(&b'(') {
            i = posix_command_substitution_end(bytes, i + 1);
        } else if b == b'$' && bytes.get(i + 1) == Some(&b'{') {
            depth += 1;
            i += 2;
        } else if b == b'}' {
            depth -= 1;
            i += 1;
            if depth == 0 {
                return i;
            }
        } else {
            i += 1;
        }
    }

    bytes.len()
}

/// `start` 指向起始反引号；返回闭合反引号之后的位置。未闭合时保守地消费到结尾。
fn posix_backtick_end(bytes: &[u8], start: usize) -> usize {
    let mut i = start + 1;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            i += 2;
        } else if bytes[i] == b'`' {
            return i + 1;
        } else {
            i += 1;
        }
    }
    bytes.len()
}

/// Windows 实际执行后端是 `cmd /C`：双引号控制 word 边界，`^` 只在引号外
/// 转义下一字符；单引号、反斜杠和反引号均按普通字符处理。
fn cmd_shell_word_end(bytes: &[u8], start: usize) -> usize {
    let mut i = start;
    let mut quoted = false;

    while i < bytes.len() {
        let b = bytes[i];
        if b == b'"' {
            quoted = !quoted;
            i += 1;
        } else if !quoted && b == b'^' && i + 1 < bytes.len() {
            i = cmd_caret_escape_end(bytes, i);
        } else if !quoted && (is_ws(b) || is_cmd_shell_operator(b)) {
            break;
        } else {
            i += 1;
        }
    }

    i
}

fn cmd_caret_escape_end(bytes: &[u8], caret: usize) -> usize {
    if bytes.get(caret + 1) == Some(&b'\r') && bytes.get(caret + 2) == Some(&b'\n') {
        caret + 3
    } else {
        (caret + 2).min(bytes.len())
    }
}

#[inline]
fn is_horizontal_ws(b: u8) -> bool {
    matches!(b, b' ' | b'\t')
}

#[inline]
fn is_shell_operator(b: u8, dialect: ShellDialect) -> bool {
    match dialect {
        ShellDialect::Posix => is_posix_shell_operator(b),
        ShellDialect::Cmd => is_cmd_shell_operator(b),
    }
}

#[inline]
fn is_posix_shell_operator(b: u8) -> bool {
    matches!(b, b';' | b'|' | b'&' | b'(' | b')' | b'<' | b'>')
}

#[inline]
fn is_cmd_shell_operator(b: u8) -> bool {
    matches!(b, b'|' | b'&' | b'(' | b')' | b'<' | b'>')
}

/// 大小写不敏感地判断 `bytes[i..]` 是否以 `needle` 开头。
fn ci_starts_with(bytes: &[u8], i: usize, needle: &[u8]) -> bool {
    if i + needle.len() > bytes.len() {
        return false;
    }
    bytes[i..i + needle.len()]
        .iter()
        .zip(needle)
        .all(|(a, b)| a.eq_ignore_ascii_case(b))
}

/// 从 `i` 起连续满足 `pred` 的字节数。
fn run_len(bytes: &[u8], i: usize, pred: impl Fn(u8) -> bool) -> usize {
    let mut j = i;
    while j < bytes.len() && pred(bytes[j]) {
        j += 1;
    }
    j - i
}

#[inline]
fn is_ws(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\n' | b'\r')
}

#[inline]
fn is_quote(b: u8) -> bool {
    matches!(b, b'"' | b'\'')
}

#[inline]
fn is_word(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

#[inline]
fn is_word_under(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

#[inline]
fn is_upper_or_digit(b: u8) -> bool {
    b.is_ascii_uppercase() || b.is_ascii_digit()
}

/// 敏感关键词集合（小写）。`match_keyword` 取最长匹配以正确处理复合形式
/// （如 `secret_key` 优先于 `secret`）。
const KEYWORDS: &[&[u8]] = &[
    b"refresh_token",
    b"access_token",
    b"private_key",
    b"privatekey",
    b"secret_key",
    b"access_key",
    b"accesskey",
    b"password",
    b"auth_token",
    b"api_key",
    b"api-key",
    b"apikey",
    b"passwd",
    b"secret",
    b"token",
];

/// 返回 `bytes[i..]` 处匹配的最长关键词的字节长度（小写比较），未命中返回 `None`。
fn match_keyword(bytes: &[u8], i: usize) -> Option<usize> {
    let mut best = 0;
    for kw in KEYWORDS {
        if kw.len() > best && ci_starts_with(bytes, i, kw) {
            best = kw.len();
        }
    }
    if best > 0 {
        Some(best)
    } else {
        None
    }
}

#[cfg(test)]
mod tests;
