//! The morning brief: news from an RSS source and the day's plans,
//! spoken one phrase at a time. Triggered by the owner's chosen phrase.
//! No keys: the news source is a plain RSS URL selected or typed in the panel.

use std::time::Duration;

use crate::{planner, settings::Settings, voice};

/// The feeds offered in the panel: key, name, address.
pub fn is_active() -> bool {
    std::sync::atomic::AtomicBool::load(&RUNNING, std::sync::atomic::Ordering::Acquire)
}

static RUNNING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// A generation counter instead of stop files: «стоп» bumps the generation,
/// the running brief sees its own generation is over and quits. A new brief
/// takes the fresh generation, so an old leftover stop can never kill it.
static GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static STOPPED_BY_USER: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static LAST_START_SECS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// «Стоп» ends the current brief.
pub fn request_stop() -> bool {
    STOPPED_BY_USER.store(true, std::sync::atomic::Ordering::Release);
    let before = GENERATION.load(std::sync::atomic::Ordering::Acquire);
    GENERATION.store(before + 1, std::sync::atomic::Ordering::Release);
    before > 0
}

pub fn current_generation() -> u64 {
    GENERATION.load(std::sync::atomic::Ordering::Acquire)
}

/// Normalizes a spoken phrase the same way the controller does: lower case,
/// yo → ye, no wake word «алиса,», no trailing punctuation.
pub fn normalize(text: &str) -> String {
    let t = text.trim().to_lowercase().replace('ё', "е");
    let t = t.strip_prefix("алиса, ").unwrap_or(&t).trim().to_owned();
    t.trim_end_matches(['?', '!', '.']).trim().to_owned()
}

/// Is this the phrase the owner chose to trigger the brief? Empty = never.
/// The trigger may hold several variants, comma-separated («новости, включи новости»).
pub fn is_trigger(phrase: &str, trigger: &str) -> bool {
    let p = normalize(phrase);
    if p.is_empty() {
        return false;
    }
    trigger.split([',', ';']).map(normalize).filter(|t| !t.is_empty()).any(|t| t == p)
}

/// Should this phrase be left to stock Alice entirely? The brief's trigger is
/// NOT intercepted unless it matches — then «доброе утро» stays hers.
pub fn trigger_from(s: &Settings) -> String {
    s.extra.get("brief_trigger").and_then(|v| v.as_str()).unwrap_or("").to_owned()
}

pub const SOURCES: [(&str, &str, &str); 6] = [
    ("ria", "РИА Новости", "https://ria.ru/export/rss2/archive/index.xml"),
    ("rbc", "РБК", "https://rssexport.rbc.ru/rbcnews/news/30/full.rss"),
    ("lenta", "Лента.ру", "https://lenta.ru/rss/news"),
    ("habr", "Хабр", "https://habr.com/ru/rss/news/?fl=ru"),
    ("kommersant", "Коммерсантъ", "https://www.kommersant.ru/RSS/news.xml"),
    ("tass", "ТАСС", "https://tass.ru/rss/v2.xml"),
];

pub fn feed_url(source: &str) -> Option<String> {
    let s = source.trim();
    if s.starts_with("https://") || s.starts_with("http://") {
        return Some(s.to_owned());
    }
    SOURCES.iter().find(|(k, _, _)| *k == s).map(|(_, _, u)| (*u).to_owned())
}

fn source_name(source: &str) -> String {
    let s = source.trim();
    SOURCES.iter().find(|(k, _, _)| *k == s).map_or(s.to_owned(), |(_, n, _)| (*n).to_owned())
}

/// One news item: the headline and the detail read out after it.
#[derive(Debug, Clone, PartialEq)]
pub struct Story {
    pub title: String,
    pub detail: String,
}

/// The first `max` items of an RSS feed: (title, plain description).
pub fn stories(xml: &str, max: usize) -> Vec<Story> {
    let mut out = Vec::new();
    let mut rest = xml;
    while out.len() < max {
        let Some(at) = ["<item", "<entry"].iter().filter_map(|t| rest.find(t)).min() else { break };
        rest = &rest[at + 5..];
        let Some(open) = rest.find("<title") else { break };
        let Some(gt) = rest[open..].find('>') else { break };
        let body = &rest[open + gt + 1..];
        let Some(close) = body.find("</title>") else { break };
        let title = clean(&body[..close]);
        rest = &body[close..];
        let detail = rest.find("<description").and_then(|d| {
            let after = &rest[d..];
            let gt = after.find('>')?;
            let body = &after[gt + 1..];
            let end = body.find("</description>")?;
            Some(clean(&body[..end]))
        }).unwrap_or_default();
        if !title.is_empty() {
            out.push(Story { title: speakable(&title), detail: speakable(&detail) });
        }
    }
    out
}

/// CDATA, tags and entities out; one plain line.
fn clean(raw: &str) -> String {
    let t = raw.trim().trim_start_matches("<![CDATA[").trim_end_matches("]]>");
    let mut s = String::with_capacity(t.len());
    let mut in_tag = false;
    for c in t.chars() {
        match c {
            '<' => in_tag = true,
            '>' if in_tag => in_tag = false,
            _ if !in_tag => s.push(c),
            _ => {}
        }
    }
    let s = s
        .replace("&quot;", "\"").replace("&#34;", "\"")
        .replace("&apos;", "'").replace("&#39;", "'")
        .replace("&laquo;", "«").replace("&raquo;", "»")
        .replace("&nbsp;", " ").replace("&#160;", " ")
        .replace("&mdash;", "—").replace("&ndash;", "–")
        .replace("&lt;", "<").replace("&gt;", ">").replace("&amp;", "&");
    numeric_entities(&s).split_whitespace().collect::<Vec<_>>().join(" ")
}

fn numeric_entities(s: &str) -> String {
    let mut out = String::new();
    let chars: Vec<char> = s.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '&' && chars.get(i + 1) == Some(&'#') {
            if let Some(end) = (i..chars.len()).find(|j| chars[*j] == ';') {
                let code: String = chars[i + 2..end].iter().collect();
                let n = if let Some(hex) = code.strip_prefix('x').or_else(|| code.strip_prefix('X')) {
                    u32::from_str_radix(hex, 16).ok()
                } else {
                    code.parse::<u32>().ok()
                };
                if let Some(c) = n.and_then(char::from_u32) {
                    out.push(c);
                    i = end + 1;
                    continue;
                }
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

/// The first `max` item titles of an RSS (or Atom) feed, as plain text.
pub fn titles(xml: &str, max: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = xml;
    while out.len() < max {
        let Some(at) = ["<item", "<entry"].iter().filter_map(|t| rest.find(t)).min() else { break };
        rest = &rest[at + 5..];
        let Some(open) = rest.find("<title") else { break };
        let Some(gt) = rest[open..].find('>') else { break };
        let body = &rest[open + gt + 1..];
        let Some(close) = body.find("</title>") else { break };
        let t = clean(&body[..close]);
        if !t.is_empty() {
            out.push(t);
        }
        rest = &body[close..];
    }
    out
}

/// Removes emoji and odd symbols so TTS does not read them as nonsense.
fn speakable(t: &str) -> String {
    t.chars()
        .map(|c| if c.is_alphanumeric() || " .,:;!?—–-«»\"'()%№+".contains(c) { c } else { ' ' })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Fetches the RSS and returns up to `max` stories (headline + detail).
pub fn news_stories(source: &str, max: usize) -> Result<Vec<Story>, String> {
    let url = feed_url(source).ok_or("источник новостей не задан")?;
    let agent = crate::google::agent().map_err(|e| e.to_string())?;
    let body = agent.get(&url).timeout(Duration::from_secs(15)).call()
        .map_err(|e| format!("нет связи с источником: {e}"))?
        .into_string().map_err(|e| e.to_string())?;
    eprintln!("brief: feed {url}: {} bytes, items={}, titles={}", body.len(), body.matches("<item").count(), body.matches("<title").count());
    let mut list: Vec<Story> = stories(&body, max.max(1) * 2).into_iter()
        .map(|s| Story { title: cut(&s.title, 160), detail: cut(&s.detail, 500) })
        .filter(|s| !s.title.is_empty()).collect();
    eprintln!("brief: parsed {} stories", list.len());
    if list.is_empty() {
        return Err("в ленте нет новостей".into());
    }
    list.truncate(max.max(1));
    Ok(list)
}

fn cut(t: &str, max: usize) -> String {
    if t.chars().count() <= max { return t.to_owned(); }
    let head: String = t.chars().take(max).collect();
    head.rsplit_once(' ').map_or(head.clone(), |(a, _)| a.to_owned())
}

/// Says news and the day's plans, one phrase at a time. «стоп» or a
/// newer trigger phrase ends the running brief (its generation is over).
pub fn run(s: &Settings) -> Vec<String> {
    // Ignore accidental double-triggers within 4 seconds while a brief is already running.
    let now = now_secs();
    let prev_start = LAST_START_SECS.load(std::sync::atomic::Ordering::Acquire);
    if is_active() && now.saturating_sub(prev_start) < 4 {
        return Vec::new();
    }
    LAST_START_SECS.store(now, std::sync::atomic::Ordering::Release);
    let was_active = is_active();
    STOPPED_BY_USER.store(false, std::sync::atomic::Ordering::Release);
    // A new brief ends any previous one: only one brief speaks at a time.
    let my_gen = GENERATION.fetch_add(1, std::sync::atomic::Ordering::AcqRel) + 1;
    if was_active {
        voice::cancel_alice();
    }
    RUNNING.store(true, std::sync::atomic::Ordering::Release);
    let mut said = Vec::new();
    crate::log::add(&crate::state_dir(), "info", "сводка: началась");
    let result = run_inner(s, my_gen, &mut said);
    if let Err(e) = result {
        eprintln!("brief: {e}");
        crate::log::add(&crate::state_dir(), "error", &format!("сводка: {e}"));
    }
    if current_generation() == my_gen {
        RUNNING.store(false, std::sync::atomic::Ordering::Release);
        crate::log::add(&crate::state_dir(), "info", &format!("сводка: сказано {} фраз", said.len()));
    }
    said
}

/// The panel's order of blocks: ids separated by commas. Blocks whose checkbox
/// is off are skipped when speaking, but stay in the saved order — so checking
/// them back puts them where they were.
fn block_order(s: &Settings) -> Vec<String> {
    let on = |k: &str| s.extra.get(k).and_then(|v| v.as_bool()).unwrap_or(true);
    let news_on = !s.extra.get("brief_news").and_then(|v| v.as_str()).unwrap_or("").trim().is_empty();
    let raw = s.extra.get("brief_order").and_then(|v| v.as_str()).unwrap_or("");
    let mut ids: Vec<String> = raw.split(',').map(|x| x.trim().to_owned()).filter(|x| !x.is_empty() && x != "weather").collect();
    // Heal older saves where a disabled block was dropped from the order.
    for id in ["plans", "news"] {
        if !ids.iter().any(|x| x == id) {
            ids.push(id.to_owned());
        }
    }
    ids.into_iter().filter(|id| match id.as_str() {
        "plans" => on("brief_plans"),
        n if n == "news" || n.starts_with("news") => news_on,
        _ => false,
    }).collect()
}

fn run_inner(s: &Settings, my_gen: u64, said: &mut Vec<String>) -> Result<(), String> {
    let mut say = |text: String| -> bool {
        // My generation is over: «стоп» said or a newer brief started.
        if current_generation() != my_gen {
            let reason = if STOPPED_BY_USER.load(std::sync::atomic::Ordering::Acquire) {
                "сводка: остановлена фразой «стоп»"
            } else {
                "сводка: заменена новым запуском"
            };
            crate::log::add(&crate::state_dir(), "info", reason);
            return false;
        }
        let finished = voice::say_wait_gen(&text, my_gen);
        if !finished || current_generation() != my_gen {
            if current_generation() == my_gen {
                request_stop();
            }
            RUNNING.store(false, std::sync::atomic::Ordering::Release);
            crate::log::add(&crate::state_dir(), "info", "сводка: прервана во время чтения");
            return false;
        }
        said.push(text.clone());
        crate::log::add(&crate::state_dir(), "phrase", &format!("сводка: {text}"));
        true
    };
    // Build every block first, then speak them in the owner's order.
    let mut blocks: Vec<(String, Vec<String>)> = Vec::new();

    if s.extra.get("brief_plans").and_then(|v| v.as_bool()).unwrap_or(true) {
        blocks.push(("plans".into(), vec![planner::agenda(Some(0))]));
    }
    let news_count = s.extra.get("brief_news_count").and_then(|v| v.as_u64()).unwrap_or(5).clamp(1, 10) as usize;
    let source = s.extra.get("brief_news").and_then(|v| v.as_str()).unwrap_or("");
    if !source.trim().is_empty() {
        match news_stories(source, news_count) {
            Ok(list) => {
                crate::log::add(&crate::state_dir(), "info", &format!("сводка: новостей загружено {}", list.len()));
                for (i, story) in list.iter().enumerate() {
                    let mut lines = vec![format!("Новость {} из {}. {}", i + 1, list.len(), story.title)];
                    if !story.detail.is_empty() && story.detail != story.title {
                        lines.push(story.detail.clone());
                    }
                    blocks.push((format!("news{}", i + 1), lines));
                }
            }
            Err(e) => {
                eprintln!("brief: news: {e}");
                crate::log::add(&crate::state_dir(), "error", &format!("сводка: новости: {e}"));
                blocks.push(("news".into(), vec!["Новости сейчас не загрузились".into()]));
            }
        }
    }
    // Speak in the configured order; `news` stands for all news blocks.
    let order = block_order(s);
    let mut spoken: Vec<String> = Vec::new();
    for id in order {
        if id == "news" {
            for (bid, lines) in blocks.iter().filter(|(b, _)| b.starts_with("news")) {
                if spoken.contains(bid) { continue; }
                for line in lines { if !say(line.clone()) { return Ok(()); } }
                spoken.push(bid.clone());
            }
        } else if let Some((bid, lines)) = blocks.iter().find(|(b, _)| *b == id) {
            for line in lines { if !say(line.clone()) { return Ok(()); } }
            spoken.push(bid.clone());
        }
    }
    // Anything not named in the order still gets said.
    for (bid, lines) in &blocks {
        if spoken.contains(bid) { continue; }
        for line in lines { if !say(line.clone()) { return Ok(()); } }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phrase_trigger_is_exact_and_optional() {
        assert!(is_trigger("Алиса, включи новости", "включи новости"));
        assert!(is_trigger("включи новости.", "Алиса, включи новости"));
        assert!(!is_trigger("доброе утро", "включи новости"));
        assert!(!is_trigger("включи новости", ""));
        // Several variants, comma-separated: any one of them triggers.
        assert!(is_trigger("новости", "новости, включи новости,"));
        assert!(is_trigger("включи новости", "новости, включи новости,"));
        assert!(!is_trigger("доброе утро", "новости, включи новости,"));
        assert_eq!(normalize(" Алиса, Включи Новости! "), "включи новости");
    }

    #[test]
    fn parses_rss_titles_and_details() {
        let xml = r#"<?xml version="1.0"?><rss><channel><title>Feed</title>
          <item><title><![CDATA[Первая &laquo;новость&raquo;]]></title><description><![CDATA[Подробности: <b>случилось</b> событие.]]></description><link>x</link></item>
          <item><title>Вторая &amp; третья</title><description>Ещё детали.</description></item></channel></rss>"#;
        let s = stories(xml, 5);
        assert_eq!(s[0].title, "Первая «новость»");
        assert_eq!(s[0].detail, "Подробности: случилось событие.");
        assert_eq!(s[1].title, "Вторая третья");
    }

    #[test]
    fn feed_url_works() {
        assert!(feed_url("kommersant").unwrap().contains("kommersant.ru"));
        assert!(feed_url("https://x.ru/rss").unwrap().contains("x.ru"));
        assert!(feed_url("").is_none());
    }
}
