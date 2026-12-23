// Text handling for fs.* and git.show: the UTF-8 BOM, the binary sniff, the Windows-1252
// fallback for files that are not UTF-8, and the language id from a file name (the maps of
// vscode-extension/src/workspace.js, so both sources answer the same).

/// Bytes looked at to decide that a file is binary (a NUL among them).
pub(crate) const BINARY_SNIFF: usize = 8192;

const BOM: [u8; 3] = [0xEF, 0xBB, 0xBF];

/// How the bytes of a file were decoded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Encoding {
    Utf8,
    Utf8Bom,
    Windows1252,
}

impl Encoding {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Encoding::Utf8 => "utf8",
            Encoding::Utf8Bom => "utf8bom",
            Encoding::Windows1252 => "windows-1252",
        }
    }
}

/// Windows-1252 for 0x80..=0x9F (WHATWG); the undefined bytes map to the C1 control of that value.
const CP1252_HIGH: [u16; 32] = [
    0x20AC, 0x0081, 0x201A, 0x0192, 0x201E, 0x2026, 0x2020, 0x2021, 0x02C6, 0x2030, 0x0160, 0x2039,
    0x0152, 0x008D, 0x017D, 0x008F, 0x0090, 0x2018, 0x2019, 0x201C, 0x201D, 0x2022, 0x2013, 0x2014,
    0x02DC, 0x2122, 0x0161, 0x203A, 0x0153, 0x009D, 0x017E, 0x0178,
];

/// A NUL in the first `BINARY_SNIFF` bytes.
pub(crate) fn is_binary(head: &[u8]) -> bool {
    let sniff = head.get(..BINARY_SNIFF).unwrap_or(head);
    sniff.contains(&0)
}

/// Strict UTF-8 (a BOM is stripped and reported), else Windows-1252 of the whole input.
/// `partial`: the bytes were cut at a cap, so an incomplete last character is fine.
pub(crate) fn decode(bytes: &[u8], partial: bool) -> (String, Encoding) {
    let (body, encoding) = match bytes.strip_prefix(&BOM) {
        Some(rest) => (rest, Encoding::Utf8Bom),
        None => (bytes, Encoding::Utf8),
    };
    match std::str::from_utf8(body) {
        Ok(text) => (text.to_owned(), encoding),
        Err(e) if partial && e.error_len().is_none() => {
            let valid = body.get(..e.valid_up_to()).unwrap_or_default();
            (String::from_utf8_lossy(valid).into_owned(), encoding)
        }
        Err(_) => (decode_1252(bytes), Encoding::Windows1252),
    }
}

/// Windows-1252: 0x80..=0x9F through the table, every other byte as Latin-1.
pub(crate) fn decode_1252(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len());
    for &b in bytes {
        let c = match b {
            0x80..=0x9F => {
                let code = CP1252_HIGH.get(usize::from(b - 0x80)).copied();
                let code = code.unwrap_or(0xFFFD);
                char::from_u32(u32::from(code)).unwrap_or('\u{FFFD}')
            }
            _ => char::from(b),
        };
        out.push(c);
    }
    out
}

/// Whether text may be written over a file holding `existing`: `Ok(true)` when it starts with a
/// UTF-8 BOM, `Ok(false)` for plain UTF-8, `Err("binary" | "legacy code page")` otherwise.
pub(crate) fn writable_text(existing: &[u8], partial: bool) -> Result<bool, &'static str> {
    if is_binary(existing) {
        return Err("binary");
    }
    let (body, had_bom) = match existing.strip_prefix(&BOM) {
        Some(rest) => (rest, true),
        None => (existing, false),
    };
    match std::str::from_utf8(body) {
        Ok(_) => Ok(had_bom),
        Err(e) if partial && e.error_len().is_none() => Ok(had_bom),
        Err(_) => Err("legacy code page"),
    }
}

/// The longest prefix of `text` that is at most `max_bytes` long and ends on a char boundary,
/// and whether anything was cut.
pub(crate) fn utf8_cut(text: &str, max_bytes: usize) -> (&str, bool) {
    if text.len() <= max_bytes {
        return (text, false);
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    (text.get(..end).unwrap_or_default(), true)
}

/// VS Code language id for a file name (whole name first, then the extension), else plaintext.
pub(crate) fn language_for(file_name: &str) -> &'static str {
    let lower = file_name.to_lowercase();
    if let Some(id) = lookup(LANGUAGE_BY_NAME, &lower) {
        return id;
    }
    // Node's path.extname: a leading dot is not an extension (".babelrc" has none).
    let ext = match lower.rfind('.') {
        Some(i) if i > 0 => lower.get(i..),
        _ => None,
    };
    let id = ext.and_then(|e| lookup(LANGUAGE_BY_EXT, e));
    id.unwrap_or("plaintext")
}

fn lookup(table: &[(&str, &'static str)], key: &str) -> Option<&'static str> {
    table.iter().find(|(k, _)| *k == key).map(|(_, v)| *v)
}

const LANGUAGE_BY_EXT: &[(&str, &str)] = &[
    (".js", "javascript"),
    (".cjs", "javascript"),
    (".mjs", "javascript"),
    (".jsx", "javascriptreact"),
    (".ts", "typescript"),
    (".cts", "typescript"),
    (".mts", "typescript"),
    (".tsx", "typescriptreact"),
    (".json", "json"),
    (".jsonc", "jsonc"),
    (".json5", "json5"),
    (".md", "markdown"),
    (".markdown", "markdown"),
    (".html", "html"),
    (".htm", "html"),
    (".css", "css"),
    (".scss", "scss"),
    (".less", "less"),
    (".vue", "vue"),
    (".svelte", "svelte"),
    (".py", "python"),
    (".pyw", "python"),
    (".java", "java"),
    (".kt", "kotlin"),
    (".kts", "kotlin"),
    (".c", "c"),
    (".h", "c"),
    (".cpp", "cpp"),
    (".cc", "cpp"),
    (".cxx", "cpp"),
    (".hpp", "cpp"),
    (".hh", "cpp"),
    (".cs", "csharp"),
    (".go", "go"),
    (".rs", "rust"),
    (".rb", "ruby"),
    (".php", "php"),
    (".swift", "swift"),
    (".dart", "dart"),
    (".lua", "lua"),
    (".r", "r"),
    (".sql", "sql"),
    (".sh", "shellscript"),
    (".bash", "shellscript"),
    (".zsh", "shellscript"),
    (".ps1", "powershell"),
    (".psm1", "powershell"),
    (".psd1", "powershell"),
    (".bat", "bat"),
    (".cmd", "bat"),
    (".xml", "xml"),
    (".svg", "xml"),
    (".xaml", "xml"),
    (".csproj", "xml"),
    (".yaml", "yaml"),
    (".yml", "yaml"),
    (".toml", "toml"),
    (".ini", "ini"),
    (".cfg", "ini"),
    (".properties", "properties"),
    (".dockerfile", "dockerfile"),
    (".gradle", "groovy"),
    (".groovy", "groovy"),
    (".txt", "plaintext"),
    (".log", "log"),
    (".env", "dotenv"),
    (".gitignore", "ignore"),
    (".vb", "vb"),
    (".fs", "fsharp"),
    (".scala", "scala"),
    (".pl", "perl"),
    (".ex", "elixir"),
    (".exs", "elixir"),
    (".erl", "erlang"),
    (".hs", "haskell"),
    (".clj", "clojure"),
    (".tex", "latex"),
    (".diff", "diff"),
    (".patch", "diff"),
    (".graphql", "graphql"),
    (".gql", "graphql"),
    (".proto", "proto3"),
];

const LANGUAGE_BY_NAME: &[(&str, &str)] = &[
    ("dockerfile", "dockerfile"),
    ("makefile", "makefile"),
    ("cmakelists.txt", "cmake"),
    (".gitignore", "ignore"),
    (".npmrc", "properties"),
    (".editorconfig", "properties"),
    (".env", "dotenv"),
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bom_is_stripped_and_reported() {
        let (text, enc) = decode(b"\xEF\xBB\xBFhi\r\n", false);
        assert_eq!(text, "hi\r\n");
        assert_eq!(enc, Encoding::Utf8Bom);
        assert_eq!(enc.as_str(), "utf8bom");
        let (text, enc) = decode("caf\u{e9}".as_bytes(), false);
        assert_eq!(text, "caf\u{e9}");
        assert_eq!(enc.as_str(), "utf8");
    }

    #[test]
    fn invalid_utf8_is_windows_1252() {
        let (text, enc) = decode(&[0x80, b' ', 0xE9], false);
        assert_eq!(text, "\u{20ac} \u{e9}");
        assert_eq!(enc, Encoding::Windows1252);
        assert_eq!(enc.as_str(), "windows-1252");
        assert_eq!(decode_1252(&[0x81, 0x9F, 0x41]), "\u{81}\u{178}A");
    }

    #[test]
    fn a_character_cut_at_the_cap_is_tolerated_when_partial() {
        let bytes = "a\u{e9}".as_bytes();
        let cut = &bytes[..2];
        assert_eq!(decode(cut, true), ("a".to_string(), Encoding::Utf8));
        assert_eq!(decode(cut, false).1, Encoding::Windows1252);
        // An invalid byte in the middle is not a cut character.
        assert_eq!(decode(&[b'a', 0xFF, b'b'], true).1, Encoding::Windows1252);
    }

    #[test]
    fn binary_sniff() {
        assert!(is_binary(b"ab\0cd"));
        assert!(!is_binary(b"abcd"));
        let mut late = vec![b'a'; BINARY_SNIFF];
        late.push(0);
        assert!(!is_binary(&late));
    }

    #[test]
    fn writable_text_cases() {
        assert_eq!(writable_text(b"plain", false), Ok(false));
        assert_eq!(writable_text(b"\xEF\xBB\xBFbom", false), Ok(true));
        assert_eq!(writable_text(b"", false), Ok(false));
        assert_eq!(writable_text(b"a\0b", false), Err("binary"));
        let legacy = [b'a', 0xE9, b'b'];
        assert_eq!(writable_text(&legacy, false), Err("legacy code page"));
        let cut = &"a\u{e9}".as_bytes()[..2];
        assert_eq!(writable_text(cut, true), Ok(false));
        assert_eq!(writable_text(cut, false), Err("legacy code page"));
    }

    #[test]
    fn languages() {
        assert_eq!(language_for("a.js"), "javascript");
        assert_eq!(language_for("Dockerfile"), "dockerfile");
        assert_eq!(language_for("x.PS1"), "powershell");
        assert_eq!(language_for(".gitignore"), "ignore");
        assert_eq!(language_for("noext"), "plaintext");
        assert_eq!(language_for(".babelrc"), "plaintext");
        assert_eq!(language_for("a.unknown"), "plaintext");
    }

    #[test]
    fn utf8_cut_keeps_char_boundaries() {
        assert_eq!(utf8_cut("abc", 5), ("abc", false));
        assert_eq!(utf8_cut("abc", 2), ("ab", true));
        assert_eq!(utf8_cut("a\u{e9}", 2), ("a", true));
        assert_eq!(utf8_cut("\u{e9}", 1), ("", true));
    }
}
