"""zcode_tokens.py 的纯函数回归测试（不读凭据、不联网）。

运行：python -m unittest discover -s scripts -p "test_zcode_tokens.py" -v

源码里刻意不写反斜杠字面量：TOML 转义一律用 BS / DQ / SQ / NL 拼接，避免编辑器转义混淆。
"""

import os
import tempfile
import unittest

import zcode_tokens as z

BS = chr(92)
DQ = chr(34)
SQ = chr(39)
NL = chr(10)
CRLF = chr(13) + chr(10)


def dquoted(text: str) -> str:
    return DQ + text + DQ


def squoted(text: str) -> str:
    return SQ + text + SQ


def toml_key(escape: str, tail: str) -> str:
    """构造带 TOML 转义的双引号键（例如 u0041 + uthorization）。"""
    return DQ + BS + escape + tail + DQ


def toml_line(key: str, value: str) -> str:
    return key + " = " + value + NL


class KeyDecodeTests(unittest.TestCase):
    def test_basic_and_escaped_keys(self) -> None:
        self.assertEqual(z._decode_toml_key(dquoted("Authorization")), "Authorization")
        self.assertEqual(z._decode_toml_key(squoted("Authorization")), "Authorization")
        self.assertEqual(z._decode_toml_key("Authorization"), "Authorization")
        self.assertEqual(
            z._decode_toml_key(toml_key("u0041", "uthorization")), "Authorization"
        )
        self.assertEqual(
            z._decode_toml_key(toml_key("U00000041", "uthorization")), "Authorization"
        )
        self.assertEqual(z._decode_toml_key(toml_key("u0064", "emo")), "demo")


class SectionParseTests(unittest.TestCase):
    def test_section_body(self) -> None:
        self.assertEqual(z._section_body("[mcp.servers.demo]"), "mcp.servers.demo")
        self.assertEqual(
            z._section_body("[ mcp . servers . demo ] # 注释"), " mcp . servers . demo "
        )
        self.assertEqual(
            z._section_body('[mcp.servers."demo[1]".headers]'),
            'mcp.servers."demo[1]".headers',
        )
        self.assertIsNone(z._section_body("[[mcp.servers.demo]]"))
        self.assertIsNone(z._section_body(dquoted("x")))

    def test_section_segments_decode_each_part(self) -> None:
        self.assertEqual(
            z._section_segments("mcp.servers." + toml_key("u0064", "emo")),
            ["mcp", "servers", "demo"],
        )
        self.assertEqual(
            z._section_segments('mcp.servers."demo[1]"'),
            ["mcp", "servers", "demo[1]"],
        )


class InlineRewriteTests(unittest.TestCase):
    def test_value_span_only_keeps_whitespace(self) -> None:
        inner = (
            ' Authorization = "Bearer old",X-Bigmodel-Authorization="Bearer old",'
            'Note="a}b" '
        )
        out, count = z._rewrite_inline_headers(inner, "J", "B")
        self.assertEqual(count, 2)
        self.assertEqual(
            out,
            ' Authorization = "Bearer J",X-Bigmodel-Authorization="Bearer B",'
            'Note="a}b" ',
        )

    def test_single_quotes_preserved(self) -> None:
        inner = (
            " Authorization = 'Bearer old', X-Bigmodel-Authorization = 'Bearer old' "
        )
        out, count = z._rewrite_inline_headers(inner, "J", "B")
        self.assertEqual(count, 2)
        self.assertIn("Authorization = 'Bearer J'", out)
        self.assertIn("X-Bigmodel-Authorization = 'Bearer B'", out)
        self.assertNotIn(dquoted("Bearer J"), out)

    def test_unquoted_value_declines(self) -> None:
        self.assertIsNone(
            z._rewrite_inline_headers(" Authorization = BearerOld ", "J", "B")
        )

    def test_value_with_escaped_quote(self) -> None:
        # 值里含转义的双引号：区间切分仍能定位整段，替换后仍是合法 TOML。
        inner = " Authorization = " + dquoted("Bearer a" + BS + DQ + "b")
        out, count = z._rewrite_inline_headers(inner, "J", "B")
        self.assertEqual(count, 1, out)
        self.assertIn(dquoted("Bearer J"), out)
        z._load_toml_bytes(("headers = {" + out + "}").encode("utf-8"))


class SpliceTests(unittest.TestCase):
    def test_table_quotes_keys_and_comments(self) -> None:
        name = toml_key("u0064", "emo")
        headers_seg = dquoted(BS + "u0068eaders")
        lines = [
            "[" + "mcp.servers." + name + "]" + NL,
            toml_line(dquoted("url"), dquoted("https://zcode.z.ai/api/v1/mcp/server/x")),
            "[" + "mcp.servers." + name + "." + headers_seg + "]" + NL,
            toml_line(squoted("Authorization"), squoted("Bearer OLD")),
            toml_line(toml_key("u0058", "-Bigmodel-Authorization"), dquoted("Bearer OLD2")),
        ]
        out, count = z._splice_auth_lines(lines, {"demo"}, "J", "B")
        text = "".join(out)
        self.assertEqual(count, 2, text)
        self.assertIn(squoted("Authorization") + " = " + squoted("Bearer J"), text)
        self.assertIn(
            toml_key("u0058", "-Bigmodel-Authorization") + " = " + dquoted("Bearer B"),
            text,
        )
        z._load_toml_bytes(text.encode("utf-8"))

    def test_env_inline_shadow_is_not_touched(self) -> None:
        lines = [
            "[mcp.servers.demo]" + NL,
            toml_line(dquoted("url"), dquoted("https://zcode.z.ai/api/v1/mcp/server/x")),
            "env = { " + "Authorization = " + dquoted("Bearer KEEP") + " }" + NL,
            "headers = { " + "Authorization = " + dquoted("Bearer OLD") + " }" + NL,
        ]
        out, count = z._splice_auth_lines(lines, {"demo"}, "J", "B")
        text = "".join(out)
        self.assertEqual(count, 1)
        self.assertIn(dquoted("Bearer KEEP"), text)
        self.assertIn(dquoted("Bearer J"), text)

    def test_plain_double_quoted_values(self) -> None:
        lines = [
            "[mcp.servers.demo]" + NL,
            toml_line(dquoted("url"), dquoted("https://zcode.z.ai/api/v1/mcp/server/x")),
            "[mcp.servers.demo.headers]" + NL,
            toml_line("Authorization", dquoted("Bearer OLD")),
            toml_line("X-Bigmodel-Authorization", dquoted("Bearer OLD2")),
        ]
        out, count = z._splice_auth_lines(lines, {"demo"}, "J", "B")
        text = "".join(out)
        self.assertEqual(count, 2, text)
        self.assertIn("Authorization = " + dquoted("Bearer J"), text)
        self.assertIn("X-Bigmodel-Authorization = " + dquoted("Bearer B"), text)


class AuthValueQuoteTests(unittest.TestCase):
    def _splice_one(self, value_line: str):
        lines = [
            "[mcp.servers.demo]" + NL,
            toml_line(dquoted("url"), dquoted("https://zcode.z.ai/api/v1/mcp/server/x")),
            "[mcp.servers.demo.headers]" + NL,
            value_line,
        ]
        return z._splice_auth_lines(lines, {"demo"}, "JWT_NEW", "BM_NEW")

    def test_double_quoted_value_with_escaped_quote(self) -> None:
        # 值里含转义的同种引号：不能把它当闭合引号提前截断。
        line = toml_line("Authorization", dquoted("Bearer a" + BS + DQ + "b"))
        out, count = self._splice_one(line)
        text = "".join(out)
        self.assertEqual(count, 1, text)
        self.assertIn(dquoted("Bearer JWT_NEW"), text)
        z._load_toml_bytes(text.encode("utf-8"))

    def test_single_quoted_value_with_double_quote(self) -> None:
        line = toml_line("Authorization", squoted("Bearer a" + DQ + "b"))
        out, count = self._splice_one(line)
        text = "".join(out)
        self.assertEqual(count, 1, text)
        self.assertIn(squoted("Bearer JWT_NEW"), text)
        z._load_toml_bytes(text.encode("utf-8"))

    def test_find_quoted_end(self) -> None:
        # start 是「开引号之后」的位置（实际调用传 m.end()）。
        escaped = DQ + "a" + BS + DQ + "b" + DQ + " rest"
        self.assertEqual(z._find_quoted_end(escaped, 1, DQ), 5)
        literal = SQ + "a" + DQ + "b" + SQ + " rest"
        self.assertEqual(z._find_quoted_end(literal, 1, SQ), 4)
        self.assertIsNone(z._find_quoted_end(DQ + "abc", 1, DQ))


class MultilineScanTests(unittest.TestCase):
    def test_escaped_triple_quote_keeps_string_open(self) -> None:
        lines = [
            "env = " + DQ * 3 + "abc" + BS + DQ * 3 + NL,
            toml_line("Authorization", dquoted("Bearer FAKE")),
            DQ * 3 + NL,
        ]
        state = None
        flags = []
        for line in lines:
            state, in_string = z._scan_toml_line(line, state)
            flags.append(in_string)
        self.assertEqual(flags, [False, True, True], flags)
        self.assertIsNone(state)

    def test_line_continuation_keeps_string_open(self) -> None:
        state, in_string = z._scan_toml_line(
            "env = " + DQ * 3 + "abc" + BS + NL, None
        )
        self.assertFalse(in_string)
        self.assertEqual(state, DQ * 3)
        state, in_string = z._scan_toml_line("续行内容" + NL, state)
        self.assertTrue(in_string)
        self.assertEqual(state, DQ * 3)

    def test_comment_with_triple_quote_does_not_open(self) -> None:
        line = toml_line("note", dquoted("x")) + "# " + DQ * 3 + " 注释" + NL
        state, in_string = z._scan_toml_line(line, None)
        self.assertFalse(in_string)
        self.assertIsNone(state)

    def test_literal_multiline_has_no_escapes(self) -> None:
        # 起始行本身要参与改写（不是内容行），状态保持到下一行。
        state, in_string = z._scan_toml_line("env = " + SQ * 3 + "abc" + NL, None)
        self.assertFalse(in_string)
        self.assertEqual(state, SQ * 3)
        # 内容行（含闭合三引号）原样跳过。
        state, in_string = z._scan_toml_line("a" + SQ * 3 + "b" + NL, state)
        self.assertTrue(in_string)
        self.assertIsNone(state)


class TomlLoadingTests(unittest.TestCase):
    def test_bom_is_accepted(self) -> None:
        doc = z._load_toml_bytes(
            bytes([0xEF, 0xBB, 0xBF])
            + (
                "[mcp.servers.demo]"
                + NL
                + toml_line(dquoted("url"), dquoted("x"))
            ).encode("utf-8")
        )
        self.assertIn("demo", doc["mcp"]["servers"])


class WriteTomlRoundTripTests(unittest.TestCase):
    def test_bom_crlf_and_single_quotes_survive(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            path = os.path.join(tmp, "rclaw.toml")
            doc = (
                chr(0xFEFF)
                + "[mcp.servers.demo]" + CRLF
                + toml_line(
                    dquoted("url"), dquoted("https://zcode.z.ai/api/v1/mcp/server/x")
                ).replace(NL, CRLF)
                + "[mcp.servers.demo.headers]" + CRLF
                + toml_line("Authorization", squoted("Bearer OLD")).replace(NL, CRLF)
                + toml_line("X-Bigmodel-Authorization", squoted("Bearer OLD2")).replace(
                    NL, CRLF
                )
            ).encode("utf-8")
            with open(path, "wb") as f:
                f.write(doc)
            count = z.write_toml(path, "JWT_NEW", "BM_NEW")
            self.assertEqual(count, 2)
            with open(path, "rb") as f:
                raw = f.read()
            self.assertTrue(
                raw.startswith(bytes([0xEF, 0xBB, 0xBF])), "BOM 必须保留"
            )
            text = raw.decode("utf-8-sig")
            self.assertIn("Authorization = " + squoted("Bearer JWT_NEW"), text)
            self.assertIn(
                "X-Bigmodel-Authorization = " + squoted("Bearer BM_NEW"), text
            )
            self.assertEqual(text.count(CRLF), 5)


if __name__ == "__main__":
    unittest.main()


class AuthValueEdgeTests(unittest.TestCase):
    def _splice(self, value_line: str):
        lines = [
            "[mcp.servers.demo]" + NL,
            toml_line(dquoted("url"), dquoted("https://zcode.z.ai/api/v1/mcp/server/x")),
            "[mcp.servers.demo.headers]" + NL,
            value_line,
        ]
        return z._splice_auth_lines(lines, {"demo"}, "JWT_NEW", "BM_NEW")

    def test_trailing_backslash_value_declines(self) -> None:
        # 值以 `\` 结尾（无闭合引号）：放弃改写（计数 0），交给写前校验兜底。
        out, count = self._splice(toml_line("Authorization", dquoted("Bearer abc" + BS)))
        self.assertEqual(count, 0, "".join(out))

    def test_empty_value_is_not_an_auth_header(self) -> None:
        out, count = self._splice(toml_line("Authorization", dquoted("")))
        self.assertEqual(count, 0, "".join(out))

    def test_bearer_with_empty_token_updates(self) -> None:
        out, count = self._splice(toml_line("Authorization", dquoted("Bearer ")))
        text = "".join(out)
        self.assertEqual(count, 1, text)
        self.assertIn(dquoted("Bearer JWT_NEW"), text)

    def test_double_quoted_value_with_single_quote(self) -> None:
        line = toml_line("Authorization", dquoted("Bearer a" + SQ + "b"))
        out, count = self._splice(line)
        text = "".join(out)
        self.assertEqual(count, 1, text)
        self.assertIn(dquoted("Bearer JWT_NEW"), text)

    def test_find_quoted_end_edges(self) -> None:
        self.assertIsNone(z._find_quoted_end(DQ + "abc" + BS, 1, DQ))
        self.assertEqual(z._find_quoted_end(DQ + DQ, 1, DQ), 1)
        self.assertIsNone(z._find_quoted_end(DQ, 1, DQ))
