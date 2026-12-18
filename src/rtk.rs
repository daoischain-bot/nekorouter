// RTK token saver: port of the effective filters from 9Router (MIT).
// Lossy git-diff/grep filters are disabled upstream and stay disabled here.
use serde_json::Value;

pub fn compress_text(input: &str) -> std::borrow::Cow<'_, str> {
    if input.len() < 400 { return std::borrow::Cow::Borrowed(input); }
    // Satu pass: dedup baris sama berurutan + collapse baris kosong,
    // tanpa Vec<String> per baris dan tanpa pass kedua.
    let mut out = String::with_capacity(input.len().min(16_384));
    let mut prev = "";
    let mut run = 0usize;
    let mut blanks = 0usize;
    let mut first = true;
    let push_line = |out: &mut String, line: &str, first: &mut bool| {
        if !*first { out.push('\n'); }
        *first = false;
        out.push_str(line);
    };
    for line in input.lines() {
        if line == prev && !line.trim().is_empty() { run += 1; continue; }
        if run > 0 {
            let marker = format!("... ({} baris sama diulang)", run);
            push_line(&mut out, &marker, &mut first);
            blanks = 0;
            run = 0;
        }
        if line.trim().is_empty() {
            blanks += 1;
            if blanks > 1 { prev = line; continue; }
        } else { blanks = 0; }
        push_line(&mut out, line, &mut first);
        prev = line;
    }
    if run > 0 {
        let marker = format!("... ({} baris sama diulang)", run);
        push_line(&mut out, &marker, &mut first);
    }
    let trimmed_len = out.trim_end().len();
    out.truncate(trimmed_len);
    if looks_like_listing(&out) { out = truncate_middle(&out, 120); }
    if out.len() > 12000 { out = truncate_middle(&out, 300); }
    std::borrow::Cow::Owned(out)
}

fn looks_like_listing(s: &str) -> bool {
    let mut total = 0usize;
    let mut pathish = 0usize;
    for l in s.lines().take(20) {
        total += 1;
        let t = l.trim();
        if t.contains('/') || t.starts_with("total ") || t.contains("modified:") || t.contains("Untracked") {
            pathish += 1;
        }
    }
    total >= 10 && pathish * 2 >= total
}

pub fn truncate_middle(s: &str, keep: usize) -> String {
    let lines: Vec<&str> = s.lines().collect();
    if lines.len() <= keep { return s.to_string(); }
    let head = keep * 2 / 3;
    let tail = keep - head;
    let omitted = lines.len() - keep;
    let mut out = lines[..head].join("\n");
    out.push_str(&format!("\n... ({} baris dipangkas RTK) ...\n", omitted));
    out.push_str(&lines[lines.len() - tail..].join("\n"));
    out
}

/// Compress tool-role message contents in an OpenAI-style request body.
pub fn compress_request(body: &mut Value) {
    if let Some(msgs) = body.get_mut("messages").and_then(|m| m.as_array_mut()) {
        for m in msgs.iter_mut() {
            let role = m.get("role").and_then(|r| r.as_str()).unwrap_or("");
            if role == "tool" || role == "function" {
                if let Some(c) = m.get("content").and_then(|c| c.as_str()) {
                    let new = compress_specific(c);
                    if new.len() < c.len() { m["content"] = Value::String(new.into_owned()); }
                }
            }
        }
    }
}

pub const CAVEMAN_PROMPT: &str = "Answer tersely. Drop filler, pleasantries, and hedging. Keep technical accuracy, code, and exact error messages intact.";
pub const PONYTAIL_PROMPT: &str = "Prefer the simplest solution that works. Reuse existing code and standard library before adding dependencies or new abstractions. Do not build for hypothetical future needs.";

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn dedup_repeated_log_lines() {
        let s = (0..50).map(|_| "ERROR timeout").collect::<Vec<_>>().join("\n");
        let out = compress_text(&s);
        assert!(out.len() < s.len());
        assert!(out.contains("diulang"));
    }
    #[test]
    fn short_text_untouched() {
        assert_eq!(compress_text("halo"), "halo");
    }
    #[test]
    fn listing_truncated() {
        let s = (0..500).map(|i| format!("src/module_{}/file.rs", i)).collect::<Vec<_>>().join("\n");
        let out = compress_text(&s);
        assert!(out.contains("dipangkas RTK"));
        assert!(out.lines().count() < 200);
    }
    #[test]
    fn tool_messages_compressed() {
        let long = (0..100).map(|_| "build output line").collect::<Vec<_>>().join("\n");
        let mut body = serde_json::json!({"messages":[{"role":"tool","content":long},{"role":"user","content":"hi"}]});
        compress_request(&mut body);
        assert!(body["messages"][0]["content"].as_str().unwrap().len() < 500);
        assert_eq!(body["messages"][1]["content"], "hi");
    }
}

/// Filter spesifik ala RTK upstream untuk output tool yang dikenali.
pub fn compress_specific(input: &str) -> std::borrow::Cow<'_, str> {
    let head: String = input.lines().take(5).collect::<Vec<_>>().join("\n").to_ascii_lowercase();
    let keep = |line: &str| -> bool {
        let l = line.to_ascii_lowercase();
        if head.contains("on branch") || head.contains("changes not staged") || head.contains("untracked files") {
            return l.contains("modified:") || l.contains("new file:") || l.contains("deleted:")
                || l.contains("renamed:") || l.contains("on branch") || l.contains("your branch")
                || line.starts_with('\t') || l.contains("no changes");
        }
        if head.contains("test session starts") || head.contains("pytest") {
            // Baris PASSED per tes dibuang, ringkasan dan kegagalan dipertahankan.
            return line.starts_with("FAILED") || line.starts_with("ERROR")
                || l.contains("short test summary") || l.contains("passed in")
                || (l.contains("failed") && l.contains("passed"))
                || l.contains("error") && !l.contains(" passed");
        }
        if head.contains("go test") || l.contains("--- fail") || l.contains("--- pass") {
            return l.contains("--- fail") || l.contains("fail\t") || l.contains("panic:")
                || l.contains("ok  \t") || l.contains("build failed");
        }
        true
    };
    let lines: Vec<&str> = input.lines().collect();
    if lines.len() < 30 { return compress_text(input); }
    let filtered: Vec<&str> = lines.iter().cloned().filter(|l| keep(l)).collect();
    if filtered.len() < lines.len() && filtered.len() >= 2 {
        let joined = filtered.join("\n");
        if joined.len() < input.len() {
            return std::borrow::Cow::Owned(format!("{}\n... (RTK filter spesifik: {} dari {} baris)", joined, filtered.len(), lines.len()));
        }
    }
    compress_text(input)
}

/// pxpipe: ganti data URI gambar raksasa di konteks dengan placeholder ringkas.
/// Gambar asli tidak dibutuhkan model teks untuk turn berikutnya.
pub fn pxpipe_request(body: &mut Value) -> usize {
    fn walk(v: &mut Value, saved: &mut usize) {
        match v {
            Value::String(s) => {
                if s.starts_with("data:image/") && s.len() > 8192 {
                    *saved += s.len();
                    *s = format!("[pxpipe: gambar data-uri {} byte dipadatkan]", s.len());
                }
            }
            Value::Array(a) => for x in a { walk(x, saved); },
            Value::Object(o) => for (_, x) in o.iter_mut() { walk(x, saved); },
            _ => {}
        }
    }
    let mut saved = 0usize;
    // Pesan terakhir tidak disentuh: gambar yang baru dikirim user untuk
    // vision harus utuh. Hanya konteks lama yang dipadatkan.
    if let Some(msgs) = body.get_mut("messages").and_then(|m| m.as_array_mut()) {
        // Hanya konteks sebelum pesan user terakhir.
        let last_user = msgs.iter().rposition(|m| m.get("role").and_then(|r| r.as_str()) == Some("user"))
            .unwrap_or(msgs.len());
        for m in msgs[..last_user].iter_mut() { walk(m, &mut saved); }
    } else {
        walk(body, &mut saved);
    }
    saved
}

#[cfg(test)]
mod tests2 {
    use super::*;
    #[test]
    fn specific_pytest_filter_saves() {
        let mut lines = vec!["test session starts".to_string()];
        for i in 0..100 { lines.push(format!("test_{} PASSED verbose detail padding padding", i)); }
        lines.push("FAILED test_x - assert 1 == 2".into());
        lines.push("1 failed, 100 passed".into());
        let input = lines.join("\n");
        let out = compress_specific(&input);
        assert!(out.len() < input.len() / 2, "{}", out.len());
        assert!(out.contains("FAILED test_x"));
    }
    #[test]
    fn pxpipe_strips_huge_data_uri() {
        let big = format!("data:image/png;base64,{}", "A".repeat(20000));
        let mut body = serde_json::json!({"messages":[{"role":"user","content":[{"type":"image_url","image_url":{"url":big}}]},{"role":"user","content":"lanjut"}]});
        let saved = pxpipe_request(&mut body);
        assert!(saved > 20000);
        assert!(body.to_string().len() < 1000);
    }
}
