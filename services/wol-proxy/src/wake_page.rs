//! The wake-up page shown while a node boots.
//!
//! Port of `wol_proxy/wake_page.py` (`WAKE_PAGE_HTML`, `render_wake_page`):
//! the page polls `GET /wol-proxy/status` and reloads once the node is
//! ready. Unlike the Python template (which hard-coded German text), every
//! string is configurable with generic English defaults; no locale-specific
//! text is baked into the code.

/// User-facing strings of the wake page; all configurable, English defaults.
/// Configurable through `triggers[].http.wakePage` in the configuration.
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct WakePage {
    /// Value of the HTML `lang` attribute.
    pub lang: String,
    /// `<title>` and the headline while the node boots.
    pub title: String,
    /// Status line shown while waiting.
    pub text: String,
    /// Headline once the node is ready.
    pub ready_title: String,
    /// Status line once the node is ready.
    pub ready_text: String,
    /// Status line while the node is waking.
    pub waking_text: String,
    /// Status line while the node still sleeps.
    pub sleeping_text: String,
}

impl Default for WakePage {
    fn default() -> Self {
        WakePage {
            lang: "en".to_string(),
            title: "Starting up".to_string(),
            text: "Wake signal sent. Please wait.".to_string(),
            ready_title: "Ready!".to_string(),
            ready_text: "Redirecting...".to_string(),
            waking_text: "Node is starting".to_string(),
            sleeping_text: "Waiting for the wake signal".to_string(),
        }
    }
}

/// Render the page for the app name shown in the title. All user-controlled
/// strings are embedded as JSON string literals; the JSON is additionally
/// escaped so that `<`, `>` and `&` become JSON unicode escapes (`\u003c`
/// &c.), which no config value can use to terminate the `<script>` block.
pub fn render(page: &WakePage, app_name: &str) -> String {
    let app_title = escape_html(&format!("{} \u{2013} {app_name}", page.title));
    let strings = serde_json::json!({
        "title": page.title,
        "text": page.text,
        "readyTitle": page.ready_title,
        "readyText": page.ready_text,
        "wakingText": page.waking_text,
        "sleepingText": page.sleeping_text,
    });
    // Serialize and neutralize the HTML-significant characters: inside a
    // <script> block a literal "</script>" in a config value would end the
    // block regardless of the JSON quotes.
    let strings = serde_json::to_string(&strings)
        .expect("string map serializes to JSON")
        .replace('<', "\\u003c")
        .replace('>', "\\u003e")
        .replace('&', "\\u0026");
    format!(
        r#"<!DOCTYPE html>
<html lang="{lang}">
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width, initial-scale=1">
  <title>{app_title}</title>
  <style>
    * {{ margin: 0; padding: 0; box-sizing: border-box; }}
    body {{
      font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', sans-serif;
      background: #0f172a; color: #e2e8f0;
      display: flex; align-items: center; justify-content: center;
      min-height: 100vh;
    }}
    .card {{
      text-align: center; max-width: 420px; padding: 2rem;
    }}
    .spinner {{
      width: 48px; height: 48px; margin: 0 auto 1.5rem;
      border: 4px solid #334155; border-top-color: #38bdf8;
      border-radius: 50%; animation: spin 1s linear infinite;
    }}
    @keyframes spin {{ to {{ transform: rotate(360deg); }} }}
    h1 {{ font-size: 1.25rem; margin-bottom: 0.5rem; }}
    #status {{ color: #94a3b8; font-size: 0.9rem; }}
    #elapsed {{ color: #64748b; font-size: 0.8rem; margin-top: 1rem; }}
    .ready .spinner {{ border-top-color: #4ade80; animation: none; }}
    .ready h1 {{ color: #4ade80; }}
  </style>
</head>
<body>
  <div class="card" id="card">
    <div class="spinner" id="spinner"></div>
    <h1 id="title"></h1>
    <p id="status"></p>
    <p id="elapsed"></p>
  </div>
  <script>
    const strings = {strings};
    const start = Date.now();
    document.getElementById('title').textContent = strings.title;
    document.getElementById('status').textContent = strings.sleepingText;
    const poll = setInterval(async () => {{
      try {{
        const r = await fetch('/wol-proxy/status');
        const d = await r.json();
        const el = document.getElementById('status');
        const sec = Math.round((Date.now() - start) / 1000);
        document.getElementById('elapsed').textContent = sec + 's';
        if (d.state === 'ready') {{
          clearInterval(poll);
          document.getElementById('card').classList.add('ready');
          document.getElementById('title').textContent = strings.readyTitle;
          el.textContent = strings.readyText;
          setTimeout(() => window.location.reload(), 500);
        }} else if (d.state === 'waking') {{
          el.textContent = strings.wakingText + ' (' + sec + 's)';
        }} else {{
          el.textContent = strings.sleepingText;
        }}
      }} catch (e) {{
        // ignore transient fetch failures
      }}
    }}, 3000);
  </script>
</body>
</html>
"#,
        lang = escape_html(&page.lang),
        strings = strings,
    )
}

/// Minimal HTML escaping for attribute/text positions outside the script.
fn escape_html(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for c in value.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            other => out.push(other),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    // Ports wol_proxy/wake_page.py: the page exists, polls
    // /wol-proxy/status and reloads when the node is ready. The Python
    // template hard-coded German text; the Rust version keeps every string
    // configurable (no hard-coded locale), which these tests assert.
    use super::*;

    #[test]
    fn page_polls_the_status_endpoint_and_reloads_when_ready() {
        let html = render(&WakePage::default(), "app.example");
        assert!(html.contains("fetch('/wol-proxy/status')"), "{html}");
        assert!(html.contains("window.location.reload()"), "{html}");
        assert!(html.contains(r#"d.state === 'ready'"#), "{html}");
    }

    #[test]
    fn strings_are_configurable_and_embedded_safely() {
        let page = WakePage {
            lang: "de".to_string(),
            title: "Startet <b>gerade</b>".to_string(),
            text: "Bitte warten".to_string(),
            ready_title: "Bereit!".to_string(),
            ready_text: "Weiterleitung...".to_string(),
            waking_text: "Node startet".to_string(),
            sleeping_text: "Warte".to_string(),
        };
        let html = render(&page, "app.example");
        assert!(html.contains(r#"lang="de""#), "{html}");
        // JSON string literals keep quotes inert; <, > and & are JSON
        // unicode escapes so no value can break out of the <script> block.
        assert!(
            html.contains(r#""title":"Startet \u003cb\u003egerade\u003c/b\u003e""#),
            "{html}"
        );
        assert!(html.contains("Warte"), "{html}");
        // The app name is HTML-escaped in the <title>.
        let escaped = render(&WakePage::default(), "<script>alert(1)</script>");
        assert!(!escaped.contains("<title><script>"), "{escaped}");
        assert!(escaped.contains("&lt;script&gt;"), "{escaped}");
    }

    #[test]
    fn script_closing_config_strings_cannot_escape_the_script_block() {
        // A config value containing "</script>" would terminate the page's
        // script block unless serialized as a JSON unicode escape.
        let page = WakePage {
            text: "evil </script><script>alert(1)</script>".to_string(),
            ..WakePage::default()
        };
        let html = render(&page, "app.example");
        assert!(
            !html.contains("</script><script>alert(1)</script>"),
            "raw tag sequence must not appear in the page: {html}"
        );
        assert!(
            html.contains(r"\u003c/script\u003e"),
            "the sequence must be escaped: {html}"
        );
    }

    #[test]
    fn defaults_are_english_and_locale_neutral() {
        let page = WakePage::default();
        assert_eq!(page.lang, "en");
        assert!(page.title.chars().all(|c| c.is_ascii() || c == '\u{2013}'));
    }
}
