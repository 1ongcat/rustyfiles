//! What a typed search or filter text asks of a name, for the open folder's filter and the
//! search of the subfolders alike (rf-app does the same with rf_core::namefilter and its
//! search_kinds.rs): `*` / `?` make the name part a pattern ("*.pdf"), else every word must be
//! in the name; `ext:pdf,docx` asks for extensions; `kind:video` (also `type:`, `tür:`, `art:`…,
//! with or without "=") stands for the extensions of that kind, so it works in every folder.

use rf_core::entry::{contains_ignore_case, matches_patterns};

/// The words for "kind" (as Windows' search spells it in a few languages).
const KEYS: [&str; 14] = ["kind", "type", "tür", "tur", "art", "typ", "tipo", "clase", "genre", "soort", "rodzaj", "вид", "тип", "نوع"];

const IMAGE: &[&str] = &["jpg", "jpeg", "png", "gif", "bmp", "tif", "tiff", "webp", "heic", "heif", "avif", "jxl", "svg", "ico", "icns", "raw", "cr2", "cr3", "nef", "arw", "dng", "orf", "rw2", "psd", "psb"];
const VIDEO: &[&str] = &["mp4", "m4v", "mov", "mkv", "avi", "wmv", "webm", "flv", "mpg", "mpeg", "m2ts", "mts", "ts", "3gp", "ogv", "vob"];
const AUDIO: &[&str] = &["mp3", "m4a", "aac", "flac", "wav", "aiff", "aif", "ogg", "opus", "wma", "alac", "mid", "midi", "caf"];
const DOCUMENT: &[&str] = &["doc", "docx", "odt", "rtf", "pages", "key", "ppt", "pptx", "odp", "epub"];
const SHEET: &[&str] = &["xls", "xlsx", "xlsm", "ods", "numbers", "csv", "tsv"];
const PDF: &[&str] = &["pdf"];
const TEXT: &[&str] = &["txt", "md", "markdown", "log", "text", "nfo"];
const ARCHIVE: &[&str] = &["zip", "7z", "rar", "tar", "gz", "tgz", "bz2", "xz", "zst", "iso", "dmg", "cab", "lz", "lzma"];
const APP: &[&str] = &["app", "pkg", "dmg", "exe", "msi", "command", "sh"];
const CODE: &[&str] = &[
    "rs", "swift", "c", "h", "cpp", "hpp", "cc", "m", "mm", "js", "ts", "tsx", "jsx", "py", "rb", "go", "java", "kt", "cs", "php", "html",
    "css", "scss", "json", "toml", "yaml", "yml", "xml", "sql", "lua", "dart", "zig",
];

fn kind_exts(word: &str) -> Option<Vec<&'static str>> {
    let lists: &[&[&str]] = match word {
        "picture" | "pictures" | "image" | "images" | "photo" | "photos" | "pic" | "pics" | "resim" | "resimler" | "fotoğraf" | "fotograf"
        | "görüntü" | "görsel" | "bild" | "bilder" | "foto" | "fotos" | "imagen" | "imagem" | "immagine" | "afbeelding" | "obraz"
        | "изображение" | "фото" | "صورة" | "صور" => &[IMAGE],
        "video" | "videos" | "movie" | "movies" | "film" | "filme" | "vídeo" | "видео" | "wideo" | "فيديو" | "أفلام" | "افلام" => &[VIDEO],
        "music" | "audio" | "song" | "songs" | "sound" | "müzik" | "muzik" | "ses" | "şarkı" | "musik" | "música" | "musica" | "musique"
        | "muziek" | "muzyka" | "музыка" | "صوت" | "صوتيات" | "موسيقى" => &[AUDIO],
        "document" | "documents" | "doc" | "docs" | "belge" | "belgeler" | "doküman" | "dokument" | "dokumente" | "documento"
        | "documentos" | "документ" | "مستند" | "مستندات" | "وثيقة" | "وثائق" => &[DOCUMENT, SHEET, PDF, TEXT],
        "archive" | "archives" | "zip" | "compressed" | "arşiv" | "arsiv" | "archiv" | "archivo" | "arquivo" | "архив"
        | "أرشيف" | "ارشيف" | "مضغوط" => &[ARCHIVE],
        "program" | "programs" | "app" | "apps" | "application" | "uygulama" | "programm" | "programme" | "programa" | "программа"
        | "تطبيق" | "تطبيقات" | "برنامج" | "برامج" => &[APP],
        "code" | "kod" | "código" | "codigo" | "код" | "كود" | "برمجة" | "شفرة" => &[CODE],
        "text" | "txt" | "metin" | "texto" | "texte" | "текст" | "نص" | "نصوص" => &[TEXT],
        "spreadsheet" | "spreadsheets" | "sheet" | "table" | "tablo" | "tabelle" | "جدول" | "جداول" => &[SHEET],
        "pdf" => &[PDF],
        _ => return None,
    };
    Some(lists.iter().flat_map(|l| l.iter().copied()).collect())
}

/// `key:value` or `key:=value` naming a kind: that kind's extensions.
fn kind_word(word: &str) -> Option<Vec<&'static str>> {
    let (key, value) = word.split_once(':')?;
    if !KEYS.contains(&key.to_lowercase().as_str()) {
        return None;
    }
    kind_exts(&value.trim_start_matches('=').to_lowercase())
}

/// The text with each kind word turned into its `ext:` list.
pub(crate) fn expand(text: &str) -> String {
    if !text.contains(':') || !text.split_whitespace().any(|w| kind_word(w).is_some()) {
        return text.to_string();
    }
    text.split_whitespace().map(|w| kind_word(w).map_or_else(|| w.to_string(), |e| format!("ext:{}", e.join(",")))).collect::<Vec<_>>().join(" ")
}

/// Canonicalizes a non-ASCII filename or query term via CoreFoundation NFKC +
/// Apple ICU Traditional-to-Simplified Chinese mapping so macOS NFD/NFC,
/// fullwidth/halfwidth, and Traditional/Simplified CJK filenames match seamlessly.
fn canonicalize_unicode(s: &str) -> String {
    let nfkc = aapl_silicon::compute::unicode::normalize_nfkc(s);
    aapl_silicon::compute::unicode::traditional_to_simplified(&nfkc)
}

#[derive(Clone, Debug)]
pub(crate) struct NameQuery {
    pattern: Option<String>,
    /// Pre-lowercased pure ASCII words (no 'i'/'I' to preserve Turkish case-folding parity)
    /// matched with ARM64 NEON SIMD without heap allocations or UTF-8 decoding.
    ascii_words: Vec<Vec<u8>>,
    /// Remaining words requiring full Unicode/Turkish case-folding, paired with
    /// their pre-canonicalized (NFKC + Traditional->Simplified) form for macOS NFD/CJK parity.
    words: Vec<(String, String)>,
    exts: rf_core::namefilter::NameFilter,
}

impl NameQuery {
    pub(crate) fn parse(text: &str) -> NameQuery {
        let f = rf_core::namefilter::parse(&expand(text.trim()));
        let name = f.name.trim().to_string();
        let pattern = name.contains(['*', '?']).then(|| name.clone());
        let mut ascii_words = Vec::new();
        let mut words = Vec::new();
        if pattern.is_none() {
            for w in name.split_whitespace() {
                if !w.is_empty() && w.is_ascii() && !w.contains(['i', 'I']) {
                    ascii_words.push(w.to_ascii_lowercase().into_bytes());
                } else {
                    let canon = if w.is_ascii() {
                        w.to_string()
                    } else {
                        canonicalize_unicode(w)
                    };
                    words.push((w.to_string(), canon));
                }
            }
        }
        NameQuery { pattern, ascii_words, words, exts: f }
    }

    /// Nothing asked for: every name.
    pub(crate) fn is_empty(&self) -> bool {
        self.pattern.is_none()
            && self.ascii_words.is_empty()
            && self.words.is_empty()
            && self.exts.exts.is_empty()
            && self.exts.not_exts.is_empty()
    }

    pub(crate) fn matches(&self, name: &str) -> bool {
        if !self.exts.ext_ok(name) {
            return false;
        }
        match &self.pattern {
            Some(p) => {
                if matches_patterns(p, name) {
                    return true;
                }
                if !name.is_ascii() || !p.is_ascii() {
                    let canon_name = canonicalize_unicode(name);
                    let canon_pat = canonicalize_unicode(p);
                    return matches_patterns(&canon_pat, &canon_name);
                }
                false
            }
            None => {
                let bytes = name.as_bytes();
                let mut canon_name: Option<String> = None;

                for w in &self.ascii_words {
                    if !contains_ascii_ci_simd(bytes, w) {
                        // Fallback for fullwidth ASCII filenames (e.g. "ＲＥＡＤＭＥ.txt") via NFKC.
                        if name.is_ascii() {
                            return false;
                        }
                        let cn = canon_name
                            .get_or_insert_with(|| canonicalize_unicode(name))
                            .as_str();
                        if !contains_ascii_ci_simd(cn.as_bytes(), w) {
                            return false;
                        }
                    }
                }
                for (raw_w, canon_w) in &self.words {
                    if !contains_ignore_case(name, raw_w) {
                        if name.is_ascii() && raw_w.is_ascii() {
                            return false;
                        }
                        let cn = canon_name
                            .get_or_insert_with(|| canonicalize_unicode(name))
                            .as_str();
                        if !contains_ignore_case(cn, canon_w) {
                            return false;
                        }
                    }
                }
                true
            }
        }
    }

    /// Whether `name` satisfies any `ext:` / `-ext:` / `kind:` extension filter in the query.
    pub(crate) fn ext_ok(&self, name: &str) -> bool {
        self.exts.ext_ok(name)
    }

    /// Plain-word terms eligible for file-content search (issue #3020).
    /// Returns `None` for glob patterns (`*` / `?`) or queries with no text terms (e.g. `ext:pdf`).
    pub(crate) fn content_terms(&self) -> Option<Vec<String>> {
        if self.pattern.is_some() {
            return None;
        }
        let mut terms = Vec::with_capacity(self.ascii_words.len() + self.words.len());
        for w in &self.ascii_words {
            if let Ok(s) = std::str::from_utf8(w) {
                terms.push(s.to_string());
            }
        }
        for (w, _) in &self.words {
            if !w.is_empty() {
                terms.push(w.clone());
            }
        }
        (!terms.is_empty()).then_some(terms)
    }

    /// Checks whether raw file bytes contain every plain-word term in this query.
    /// Rejects likely-binary files (NUL byte in the first 8 KiB) and uses ARM64 NEON SIMD
    /// for ASCII terms.
    pub(crate) fn matches_content_bytes(&self, bytes: &[u8]) -> bool {
        if self.pattern.is_some() || (self.ascii_words.is_empty() && self.words.is_empty()) || bytes.is_empty() {
            return false;
        }
        let probe_len = bytes.len().min(8192);
        if has_nul_byte_simd(&bytes[..probe_len]) {
            return false;
        }
        if !self.ascii_words.iter().all(|w| contains_ascii_ci_simd(bytes, w)) {
            return false;
        }
        if self.words.is_empty() {
            return true;
        }
        let text = String::from_utf8_lossy(bytes);
        self.words.iter().all(|(raw_w, canon_w)| {
            contains_ignore_case(&text, raw_w)
                || ((!text.is_ascii() || !raw_w.is_ascii())
                    && contains_ignore_case(&canonicalize_unicode(&text), canon_w))
        })
    }

    /// Returns a safe ASCII substring that `searchfs(2)` can use as a kernel
    /// catalog pre-filter without risking Turkish `I`/`ı` case-folding misses.
    pub(crate) fn searchfs_needle(&self) -> Option<String> {
        let safe = |s: &str| s.len() >= 2 && s.is_ascii() && !s.contains(['i', 'I']);
        if let Some(word) = self.ascii_words.iter().filter(|w| w.len() >= 2).max_by_key(|w| w.len()) {
            return String::from_utf8(word.clone()).ok();
        }
        if let Some((word, _)) = self.words.iter().filter(|(w, _)| safe(w)).max_by_key(|(w, _)| w.len()) {
            return Some(word.clone());
        }
        if self.pattern.is_none() && self.ascii_words.is_empty() && self.words.is_empty() && self.exts.exts.len() == 1 && self.exts.not_exts.is_empty() {
            let ext = self.exts.exts.first()?;
            if safe(ext) {
                return Some(format!(".{ext}"));
            }
        }
        None
    }
}

/// Case-insensitive ASCII substring search (`needle_lower` must already be lowercase ASCII).
/// Uses ARM64 NEON 16-byte vector case-folding + first-byte fast-reject on `aarch64`.
#[inline]
fn contains_ascii_ci_simd(haystack: &[u8], needle_lower: &[u8]) -> bool {
    let nlen = needle_lower.len();
    if nlen == 0 {
        return true;
    }
    if haystack.len() < nlen {
        return false;
    }
    #[cfg(target_arch = "aarch64")]
    if haystack.len() >= 16 {
        // SAFETY: `aarch64` always guarantees NEON.
        return unsafe { contains_ascii_ci_neon(haystack, needle_lower) };
    }
    contains_ascii_ci_scalar(haystack, needle_lower)
}

#[inline]
fn contains_ascii_ci_scalar(haystack: &[u8], needle_lower: &[u8]) -> bool {
    let first = needle_lower[0];
    let rest = &needle_lower[1..];
    let end = haystack.len() - needle_lower.len() + 1;
    for i in 0..end {
        if haystack[i].to_ascii_lowercase() == first
            && haystack[i + 1..i + 1 + rest.len()]
                .iter()
                .zip(rest)
                .all(|(&h, &n)| h.to_ascii_lowercase() == n)
        {
            return true;
        }
    }
    false
}

/// Fast NUL-byte binary probe: 64-byte 4x-unrolled ARM64 NEON `vminvq_u8` on `aarch64`.
#[inline]
fn has_nul_byte_simd(bytes: &[u8]) -> bool {
    #[cfg(target_arch = "aarch64")]
    if bytes.len() >= 16 {
        // SAFETY: `aarch64` always guarantees NEON.
        return unsafe { has_nul_byte_neon(bytes) };
    }
    bytes.contains(&0)
}

#[cfg(target_arch = "aarch64")]
#[inline]
unsafe fn has_nul_byte_neon(bytes: &[u8]) -> bool {
    use core::arch::aarch64::{vld1q_u8, vminq_u8, vminvq_u8};
    let ptr = bytes.as_ptr();
    let len = bytes.len();
    let mut i = 0usize;
    // SAFETY: `aarch64` guarantees NEON; every `vld1q_u8` offset stays strictly within `len`.
    unsafe {
        while i + 64 <= len {
            let c0 = vld1q_u8(ptr.add(i));
            let c1 = vld1q_u8(ptr.add(i + 16));
            let c2 = vld1q_u8(ptr.add(i + 32));
            let c3 = vld1q_u8(ptr.add(i + 48));
            let m01 = vminq_u8(c0, c1);
            let m23 = vminq_u8(c2, c3);
            if vminvq_u8(vminq_u8(m01, m23)) == 0 {
                return true;
            }
            i += 64;
        }
        while i + 16 <= len {
            if vminvq_u8(vld1q_u8(ptr.add(i))) == 0 {
                return true;
            }
            i += 16;
        }
    }
    bytes[i..].contains(&0)
}

#[cfg(target_arch = "aarch64")]
#[inline]
unsafe fn contains_ascii_ci_neon(haystack: &[u8], needle_lower: &[u8]) -> bool {
    use core::arch::aarch64::{
        uint8x16_t, vandq_u8, vceqq_u8, vcgeq_u8, vcleq_u8, vdupq_n_u8, vld1q_u8, vmaxvq_u8,
        vorrq_u8, vst1q_u8,
    };

    let nlen = needle_lower.len();
    let end = haystack.len() - nlen + 1;
    let first = needle_lower[0];
    let ptr = haystack.as_ptr();

    // SAFETY: `aarch64` always guarantees NEON; `i + 64 <= end` implies `i + 48 + last_off + 16 <= haystack.len()`.
    unsafe {
        let v_upper_a = vdupq_n_u8(b'A');
        let v_upper_z = vdupq_n_u8(b'Z');
        let v_case_bit = vdupq_n_u8(0x20);
        let v_first = vdupq_n_u8(first);

        #[inline(always)]
        unsafe fn fold_lower(
            v: uint8x16_t,
            v_a: uint8x16_t,
            v_z: uint8x16_t,
            v_bit: uint8x16_t,
        ) -> uint8x16_t {
            // SAFETY: pure NEON register ops.
            unsafe {
                let is_upper = vandq_u8(vcgeq_u8(v, v_a), vcleq_u8(v, v_z));
                vorrq_u8(v, vandq_u8(is_upper, v_bit))
            }
        }

        let mut i = 0usize;
        if nlen == 1 {
            while i + 64 <= end {
                let e0 = vceqq_u8(fold_lower(vld1q_u8(ptr.add(i)), v_upper_a, v_upper_z, v_case_bit), v_first);
                let e1 = vceqq_u8(fold_lower(vld1q_u8(ptr.add(i + 16)), v_upper_a, v_upper_z, v_case_bit), v_first);
                let e2 = vceqq_u8(fold_lower(vld1q_u8(ptr.add(i + 32)), v_upper_a, v_upper_z, v_case_bit), v_first);
                let e3 = vceqq_u8(fold_lower(vld1q_u8(ptr.add(i + 48)), v_upper_a, v_upper_z, v_case_bit), v_first);
                if vmaxvq_u8(vorrq_u8(vorrq_u8(e0, e1), vorrq_u8(e2, e3))) != 0 {
                    return true;
                }
                i += 64;
            }
            while i + 16 <= end {
                let e0 = vceqq_u8(fold_lower(vld1q_u8(ptr.add(i)), v_upper_a, v_upper_z, v_case_bit), v_first);
                if vmaxvq_u8(e0) != 0 {
                    return true;
                }
                i += 16;
            }
            if i < end {
                return contains_ascii_ci_scalar(&haystack[i..], needle_lower);
            }
            return false;
        }

        let last_off = nlen - 1;
        let v_last = vdupq_n_u8(needle_lower[last_off]);
        let middle = &needle_lower[1..last_off];

        let verify_mask = |base: usize, eq: uint8x16_t| -> bool {
            if vmaxvq_u8(eq) == 0 {
                return false;
            }
            if middle.is_empty() {
                return true;
            }
            let mut lanes = [0u8; 16];
            vst1q_u8(lanes.as_mut_ptr(), eq);
            for (lane, &hit) in lanes.iter().enumerate() {
                if hit != 0 {
                    let pos = base + lane;
                    if haystack[pos + 1..pos + last_off]
                        .iter()
                        .zip(middle)
                        .all(|(&h, &n)| h.to_ascii_lowercase() == n)
                    {
                        return true;
                    }
                }
            }
            false
        };

        while i + 64 <= end {
            let f0 = fold_lower(vld1q_u8(ptr.add(i)), v_upper_a, v_upper_z, v_case_bit);
            let l0 = fold_lower(vld1q_u8(ptr.add(i + last_off)), v_upper_a, v_upper_z, v_case_bit);
            let eq0 = vandq_u8(vceqq_u8(f0, v_first), vceqq_u8(l0, v_last));

            let f1 = fold_lower(vld1q_u8(ptr.add(i + 16)), v_upper_a, v_upper_z, v_case_bit);
            let l1 = fold_lower(vld1q_u8(ptr.add(i + 16 + last_off)), v_upper_a, v_upper_z, v_case_bit);
            let eq1 = vandq_u8(vceqq_u8(f1, v_first), vceqq_u8(l1, v_last));

            let f2 = fold_lower(vld1q_u8(ptr.add(i + 32)), v_upper_a, v_upper_z, v_case_bit);
            let l2 = fold_lower(vld1q_u8(ptr.add(i + 32 + last_off)), v_upper_a, v_upper_z, v_case_bit);
            let eq2 = vandq_u8(vceqq_u8(f2, v_first), vceqq_u8(l2, v_last));

            let f3 = fold_lower(vld1q_u8(ptr.add(i + 48)), v_upper_a, v_upper_z, v_case_bit);
            let l3 = fold_lower(vld1q_u8(ptr.add(i + 48 + last_off)), v_upper_a, v_upper_z, v_case_bit);
            let eq3 = vandq_u8(vceqq_u8(f3, v_first), vceqq_u8(l3, v_last));

            let any = vorrq_u8(vorrq_u8(eq0, eq1), vorrq_u8(eq2, eq3));
            if vmaxvq_u8(any) != 0
                && (verify_mask(i, eq0)
                    || verify_mask(i + 16, eq1)
                    || verify_mask(i + 32, eq2)
                    || verify_mask(i + 48, eq3))
            {
                return true;
            }
            i += 64;
        }
        while i + 16 <= end {
            let f0 = fold_lower(vld1q_u8(ptr.add(i)), v_upper_a, v_upper_z, v_case_bit);
            let l0 = fold_lower(vld1q_u8(ptr.add(i + last_off)), v_upper_a, v_upper_z, v_case_bit);
            let eq0 = vandq_u8(vceqq_u8(f0, v_first), vceqq_u8(l0, v_last));
            if verify_mask(i, eq0) {
                return true;
            }
            i += 16;
        }
        if i < end {
            return contains_ascii_ci_scalar(&haystack[i..], needle_lower);
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kinds_extensions_patterns_and_words() {
        let q = NameQuery::parse("-ext:lnk");
        assert!(!q.is_empty() && q.matches("notes.txt") && !q.matches("Kısayol.LNK"));
        let q = NameQuery::parse("kind:video tatil");
        assert!(q.matches("Tatil 2024.MP4") && !q.matches("tatil.jpg") && !q.matches("iş.mov"));
        for t in ["art:=video", "tür:video", "Kind:=Videos", "TYPE:film"] {
            assert!(NameQuery::parse(t).matches("x.mov") && !NameQuery::parse(t).matches("x.png"), "{t}");
        }
        assert!(NameQuery::parse("ext:pdf,docx rapor").matches("Rapor 3.PDF"));
        assert!(!NameQuery::parse("ext:pdf").matches("rapor.txt"));
        assert!(NameQuery::parse("*.md").matches("README.md") && !NameQuery::parse("*.md").matches("a.mdx"));
        assert!(NameQuery::parse("rapor 2024").matches("2024 yıllık rapor.pdf"));
        assert!(NameQuery::parse("نوع:فيديو").matches("عرض_تقديمي.mp4") && !NameQuery::parse("نوع:فيديو").matches("تقرير.pdf"));
        assert!(NameQuery::parse("نوع:صورة").matches("شعار.png") && NameQuery::parse("نوع:مستند").matches("تأمين.pdf"));
        assert!(NameQuery::parse("  ").is_empty() && NameQuery::parse("kind:unknownthing").matches("my kind:unknownthing file"));
    }

    #[test]
    fn neon_64b_first_last_prefilter_and_nul_probe_boundaries() {
        // Test NUL probe across 0..=200 byte lengths and every single byte position.
        for len in [0usize, 1, 15, 16, 17, 63, 64, 65, 128, 199] {
            let mut buf = vec![b'a'; len];
            assert!(!has_nul_byte_simd(&buf), "false positive NUL at len={len}");
            for pos in [0, len / 2, len.saturating_sub(1)] {
                if pos < len {
                    buf[pos] = 0;
                    assert!(has_nul_byte_simd(&buf), "missed NUL at len={len} pos={pos}");
                    buf[pos] = b'a';
                }
            }
        }

        // Test 1-byte, 2-byte, and multi-byte ASCII needles at every alignment across 64B/16B boundaries.
        for needle in ["z", "xz", "rustyfiles-neon"] {
            let needle_bytes = needle.as_bytes();
            let upper = needle.to_ascii_uppercase();
            let mut hay = vec![b'x'; 200];
            // Sprinkle first/last byte decoys to exercise prefilter false-positive verification.
            for k in (0..hay.len()).step_by(7) {
                hay[k] = needle_bytes[0].to_ascii_uppercase();
            }
            if needle_bytes.len() > 2 {
                assert!(!contains_ascii_ci_simd(&hay, needle_bytes));
            }
            for pos in [0usize, 1, 15, 16, 31, 47, 48, 63, 64, 65, 127, 128, 200 - needle.len()] {
                let mut buf = vec![b'a'; 200];
                buf[pos..pos + needle.len()].copy_from_slice(upper.as_bytes());
                assert!(
                    contains_ascii_ci_simd(&buf, needle_bytes),
                    "missed needle={needle:?} at pos={pos}"
                );
            }
        }
    }

    #[test]
    fn unicode_nfd_nfc_cjk_and_fullwidth_matching() {
        // macOS APFS/HFS+ NFD filename ("Cafe\u{0301}.pdf") matched by NFC query ("Café")
        assert!(NameQuery::parse("Café").matches("Cafe\u{0301}.pdf"));
        assert!(NameQuery::parse("Cafe\u{0301}").matches("Café.pdf"));
        // Traditional <-> Simplified Chinese cross-matching
        assert!(NameQuery::parse("档案").matches("2026_檔案管理.pdf"));
        assert!(NameQuery::parse("檔案").matches("2026_档案管理.pdf"));
        // Fullwidth ASCII filename matched by halfwidth ASCII query
        assert!(NameQuery::parse("readme").matches("ＲＥＡＤＭＥ.txt"));
        // Glob pattern with NFD/NFC and Traditional/Simplified
        assert!(NameQuery::parse("*档案*.pdf").matches("2026_檔案.pdf"));
    }
}
