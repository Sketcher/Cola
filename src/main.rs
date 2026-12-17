use axum::{extract::State, http::header, response::{Html, IntoResponse}, routing::{get, post}, Json, Router};
use chrono::{Datelike, Local, NaiveDate};
use regex::Regex;
use reqwest::Url;
use scraper::{Html as Doc, Selector};
use serde::{Deserialize, Serialize};
use std::{collections::{HashSet, VecDeque}, sync::Arc, time::Duration};
use tokio::sync::{Mutex, RwLock};

#[derive(Deserialize, Clone)]
struct Source { store: String, pages: Vec<String> }
#[derive(Serialize, Clone)]
struct Deal { store: String, brand: String, size: String, product: String, price: String, valid_from: String, valid_to: String, dated: bool, url: String }
#[derive(Serialize, Clone)]
struct Status { store: String, ok: bool, count: usize, message: String, log: Vec<String> }
#[derive(Serialize, Clone, Default)]
struct Snapshot { deals: Vec<Deal>, status: Vec<Status>, updated: Option<String> }
struct App { snap: RwLock<Snapshot>, sources: Vec<Source>, lock: Mutex<()> }

fn ymd(d: &str, m: &str, y: Option<&str>, today: NaiveDate) -> Option<NaiveDate> {
    NaiveDate::from_ymd_opt(y.and_then(|y| y.parse().ok()).unwrap_or(today.year()), m.parse().ok()?, d.parse().ok()?)
}

/// Nájde "17.12. - 23.12.2026", "od 17. 12. do 23. 12." a pod.
fn find_range(text: &str, today: NaiveDate) -> Option<(NaiveDate, NaiveDate)> {
    let re = Regex::new(r"(?i)(\d{1,2})\.\s*(\d{1,2})\.(?:\s*(\d{4}))?\s*(?:-|–|—|do|až)\s*(\d{1,2})\.\s*(\d{1,2})\.(?:\s*(\d{4}))?").unwrap();
    let c = re.captures(text)?;
    let b = ymd(&c[4], &c[5], c.get(6).map(|m| m.as_str()), today)?;
    let mut a = ymd(&c[1], &c[2], c.get(3).map(|m| m.as_str()), today)?;
    if a > b { a = a.with_year(a.year() - 1).unwrap_or(a); }
    Some((a, b))
}

fn cut(t: &str, mut i: usize, up: bool) -> usize {
    i = i.min(t.len());
    while !t.is_char_boundary(i) { if up { i += 1 } else { i -= 1 } }
    i
}

fn mine(store: &str, url: &str, text: &str, today: NaiveDate) -> Vec<Deal> {
    let brand_re = Regex::new(r"(?i)coca[\s-]?cola|pepsi").unwrap();
    let size_re = Regex::new(r"(?i)(?:^|[^\d,.])(1[,.]5|2)\s*l(?:itr\w*)?\b").unwrap();
    let price_re = Regex::new(r"(?i)\d{1,2}[,.]\d{2}\s*(?:€|eur)").unwrap();
    let doc_range = find_range(text, today);
    let mut out: Vec<Deal> = vec![];
    for m in brand_re.find_iter(text) {
        let w = &text[cut(text, m.start().saturating_sub(40), false)..cut(text, m.end() + 170, true)];
        let Some(sz) = size_re.captures(w) else { continue };
        let size = if sz[1].starts_with('1') { "1,5 l" } else { "2 l" };
        let brand = if m.as_str().to_lowercase().contains("pepsi") { "Pepsi" } else { "Coca-Cola" };
        let range = find_range(w, today).or(doc_range);
        if let Some((a, b)) = range { if today < a || today > b { continue; } }
        let price = price_re.find(&text[m.start()..cut(text, m.end() + 170, true)]).map(|p| p.as_str().to_string()).unwrap_or_default();
        let label = text[m.start()..cut(text, m.start() + 70, true)].split_whitespace().collect::<Vec<_>>().join(" ");
        let d = Deal { store: store.into(), brand: brand.into(), size: size.into(), product: label, price,
            valid_from: range.map(|r| r.0.to_string()).unwrap_or_default(), valid_to: range.map(|r| r.1.to_string()).unwrap_or_default(),
            dated: range.is_some(), url: url.into() };
        if !out.iter().any(|x| x.brand == d.brand && x.size == d.size && x.price == d.price) { out.push(d); }
    }
    out
}

fn unescape(s: &str) -> String {
    let re = Regex::new(r"\\u([0-9a-fA-F]{4})").unwrap();
    re.replace_all(s, |c: &regex::Captures| char::from_u32(u32::from_str_radix(&c[1], 16).unwrap_or(32)).unwrap_or(' ').to_string()).into_owned()
}

fn html_text_links(html: &str, base: &Url) -> (String, Vec<String>) {
    let doc = Doc::parse_document(html);
    let text = unescape(&doc.root_element().text().collect::<Vec<_>>().join(" "));
    let a = Selector::parse("a[href]").unwrap();
    let kw = ["letak", "leták", "letaky", "akcie", "akcia", "akcii", "ponuk", "flyer", "promotion", "prospekt", ".pdf"];
    let host = |u: &Url| u.host_str().unwrap_or("").trim_start_matches("www.").to_string();
    let links = doc.select(&a).filter_map(|e| {
        let mut u = base.join(e.value().attr("href")?).ok()?;
        u.set_fragment(None);
        let s = u.as_str().to_lowercase();
        let pdf = s.contains(".pdf");
        ((pdf || host(&u) == host(base)) && u.scheme().starts_with("http") && kw.iter().any(|k| s.contains(k))).then(|| u.to_string())
    }).collect();
    (text, links)
}

async fn pdf_text(bytes: Vec<u8>) -> String {
    tokio::task::spawn_blocking(move || {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| pdf_extract::extract_text_from_mem(&bytes).unwrap_or_default())).unwrap_or_default()
    }).await.unwrap_or_default()
}

async fn crawl(client: &reqwest::Client, src: &Source, today: NaiveDate) -> (Status, Vec<Deal>) {
    let mut q: VecDeque<(String, u8)> = src.pages.iter().map(|p| (p.clone(), 0)).collect();
    let (mut seen, mut log, mut deals, mut fetched, mut pdfs) = (HashSet::new(), vec![], vec![], 0, 0);
    while let Some((url, depth)) = q.pop_front() {
        if fetched >= 14 || !seen.insert(url.clone()) { continue; }
        let Ok(base) = Url::parse(&url) else { continue };
        let resp = match client.get(&url).send().await { Ok(r) => r, Err(e) => { log.push(format!("✗ {url}: {e}")); continue } };
        if !resp.status().is_success() { log.push(format!("✗ {url}: HTTP {}", resp.status())); continue; }
        let ct = resp.headers().get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or("").to_lowercase();
        let Ok(bytes) = resp.bytes().await else { continue };
        fetched += 1;
        let is_pdf = ct.contains("pdf") || url.to_lowercase().contains(".pdf");
        let (text, links) = if is_pdf {
            if pdfs >= 4 { continue; }
            pdfs += 1;
            (pdf_text(bytes.to_vec()).await, vec![])
        } else { html_text_links(&String::from_utf8_lossy(&bytes), &base) };
        let found = mine(&src.store, &url, &text, today);
        log.push(format!("✓ {url} ({} kB, text {} znakov, zhôd {}){}", bytes.len() / 1024, text.len(), found.len(), if is_pdf { " PDF" } else { "" }));
        deals.extend(found);
        if depth < 1 { for l in links { q.push_back((l, depth + 1)); } }
    }
    let ok = fetched > 0;
    let mut seen_d = HashSet::new();
    deals.retain(|d: &Deal| seen_d.insert((d.brand.clone(), d.size.clone(), d.price.clone())));
    let message = if !ok { "stránky sa nepodarilo načítať".into() } else if deals.is_empty() { "žiadna aktuálna akcia".into() } else { "ok".into() };
    (Status { store: src.store.clone(), ok, count: deals.len(), message, log }, deals)
}

async fn refresh(app: &Arc<App>) {
    let _g = app.lock.lock().await;
    let client = reqwest::Client::builder().timeout(Duration::from_secs(25))
        .user_agent("Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 Chrome/124 Safari/537.36")
        .redirect(reqwest::redirect::Policy::limited(8)).build().unwrap();
    let today = Local::now().date_naive();
    let (mut deals, mut status) = (vec![], vec![]);
    for s in &app.sources {
        let (st, d) = crawl(&client, s, today).await;
        deals.extend(d);
        status.push(st);
    }
    deals.sort_by(|a: &Deal, b: &Deal| b.dated.cmp(&a.dated).then(a.valid_to.cmp(&b.valid_to)));
    *app.snap.write().await = Snapshot { deals, status, updated: Some(Local::now().format("%d.%m.%Y %H:%M").to_string()) };
}

async fn deals(State(a): State<Arc<App>>) -> Json<Snapshot> { Json(a.snap.read().await.clone()) }
async fn do_refresh(State(a): State<Arc<App>>) -> Json<Snapshot> { refresh(&a).await; Json(a.snap.read().await.clone()) }
async fn index() -> Html<&'static str> { Html(include_str!("../static/index.html")) }
async fn manifest() -> impl IntoResponse { ([(header::CONTENT_TYPE, "application/manifest+json")], include_str!("../static/manifest.webmanifest")) }
async fn sw() -> impl IntoResponse { ([(header::CONTENT_TYPE, "text/javascript"), (header::CACHE_CONTROL, "no-cache")], include_str!("../static/sw.js")) }
async fn icon() -> impl IntoResponse { ([(header::CONTENT_TYPE, "image/svg+xml")], include_str!("../static/icon.svg")) }

#[tokio::main]
async fn main() {
    let raw = std::fs::read_to_string(std::env::var("SOURCES_FILE").unwrap_or("sources.json".into()))
        .unwrap_or_else(|_| include_str!("../sources.json").to_string());
    let sources: Vec<Source> = serde_json::from_str(&raw).expect("neplatný sources.json");
    let app = Arc::new(App { snap: RwLock::new(Snapshot::default()), sources, lock: Mutex::new(()) });
    let bg = app.clone();
    tokio::spawn(async move { loop { refresh(&bg).await; tokio::time::sleep(Duration::from_secs(6 * 3600)).await; } });
    let router = Router::new().route("/", get(index)).route("/api/deals", get(deals)).route("/api/refresh", post(do_refresh))
        .route("/manifest.webmanifest", get(manifest)).route("/sw.js", get(sw)).route("/icon.svg", get(icon)).with_state(app);
    let port = std::env::var("PORT").unwrap_or("8080".into());
    let l = tokio::net::TcpListener::bind(format!("0.0.0.0:{port}")).await.unwrap();
    println!("Beží na http://0.0.0.0:{port}");
    axum::serve(l, router).await.unwrap();
}
