use axum::{extract::State, http::header, response::{Html, IntoResponse}, routing::{get, post}, Json, Router};
use chrono::{Datelike, Duration as CDur, Local, NaiveDate};
use regex::Regex;
use scraper::{Html as Doc, Selector};
use serde::{Deserialize, Serialize};
use std::{sync::Arc, time::Duration};
use tokio::sync::{Mutex, RwLock};

#[derive(Deserialize, Clone)]
struct Source { store: String, url: String, item: String, name: String, price: String, dates: String }

#[derive(Serialize, Clone)]
struct Deal { store: String, brand: String, size: String, product: String, price: String, valid_from: String, valid_to: String, url: String }

#[derive(Serialize, Clone)]
struct Status { store: String, ok: bool, count: usize, message: String }

#[derive(Serialize, Clone, Default)]
struct Snapshot { deals: Vec<Deal>, status: Vec<Status>, updated: Option<String> }

struct App { snap: RwLock<Snapshot>, sources: Vec<Source>, lock: Mutex<()> }

fn parse_dates(text: &str, today: NaiveDate) -> Option<(NaiveDate, NaiveDate)> {
    let re = Regex::new(r"(\d{1,2})\.\s*(\d{1,2})\.(?:\s*(\d{4}))?").unwrap();
    let mut v = vec![];
    for c in re.captures_iter(text) {
        let y = c.get(3).and_then(|m| m.as_str().parse().ok()).unwrap_or(today.year());
        if let Some(d) = NaiveDate::from_ymd_opt(y, c[2].parse().ok()?, c[1].parse().ok()?) { v.push(d); }
    }
    match v.as_slice() {
        [a, b, ..] => { let b = if b < a { b.with_year(b.year() + 1).unwrap_or(*b) } else { *b }; Some((*a, b)) }
        [a] => Some((today, *a)),
        _ => None,
    }
}

fn scrape(src: &Source, html: &str, today: NaiveDate) -> Result<Vec<Deal>, String> {
    let sel = |s: &str| Selector::parse(s).map_err(|e| format!("zlý selektor '{s}': {e:?}"));
    let (item, name, price, dates) = (sel(&src.item)?, sel(&src.name)?, sel(&src.price)?, sel(&src.dates)?);
    let size_re = Regex::new(r"(?i)(?:^|[^\d,.])(1[,.]5|2)\s*l(?:itr\w*)?\b").unwrap();
    let txt = |e: scraper::ElementRef, s: &Selector| e.select(s).next().map(|x| x.text().collect::<Vec<_>>().join(" ").split_whitespace().collect::<Vec<_>>().join(" ")).unwrap_or_default();
    let doc = Doc::parse_document(html);
    let mut out: Vec<Deal> = vec![];
    for el in doc.select(&item) {
        let all = el.text().collect::<Vec<_>>().join(" ");
        let low = all.to_lowercase();
        let brand = if low.contains("coca") { "Coca-Cola" } else if low.contains("pepsi") { "Pepsi" } else { continue };
        let Some(sz) = size_re.captures(&all) else { continue };
        let size = if sz[1].starts_with('1') { "1,5 l" } else { "2 l" };
        let Some((from, to)) = parse_dates(&format!("{} {}", txt(el, &dates), all), today) else { continue };
        if today < from || today > to { continue; } // len aktuálne akcie
        let n = txt(el, &name);
        let d = Deal { store: src.store.clone(), brand: brand.into(), size: size.into(),
            product: if n.is_empty() { all.split_whitespace().take(8).collect::<Vec<_>>().join(" ") } else { n },
            price: txt(el, &price), valid_from: from.to_string(), valid_to: to.to_string(), url: src.url.clone() };
        if !out.iter().any(|x| x.product == d.product && x.valid_from == d.valid_from) { out.push(d); }
    }
    Ok(out)
}

async fn refresh(app: &Arc<App>) {
    let _g = app.lock.lock().await;
    let client = reqwest::Client::builder().timeout(Duration::from_secs(20))
        .user_agent("Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 Chrome/124 Safari/537.36")
        .build().unwrap();
    let today = Local::now().date_naive();
    let (mut deals, mut status) = (vec![], vec![]);
    for s in &app.sources {
        let res = match client.get(&s.url).send().await {
            Ok(r) if r.status().is_success() => match r.text().await { Ok(t) => scrape(s, &t, today), Err(e) => Err(e.to_string()) },
            Ok(r) => Err(format!("HTTP {}", r.status())),
            Err(e) => Err(format!("nedostupné: {e}")),
        };
        match res {
            Ok(d) => { status.push(Status { store: s.store.clone(), ok: true, count: d.len(), message: if d.is_empty() { "žiadna aktuálna akcia".into() } else { "ok".into() } }); deals.extend(d); }
            Err(m) => status.push(Status { store: s.store.clone(), ok: false, count: 0, message: m }),
        }
    }
    deals.sort_by(|a, b| a.valid_to.cmp(&b.valid_to));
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
    let _ = CDur::zero();
    let router = Router::new().route("/", get(index)).route("/api/deals", get(deals)).route("/api/refresh", post(do_refresh))
        .route("/manifest.webmanifest", get(manifest)).route("/sw.js", get(sw)).route("/icon.svg", get(icon)).with_state(app);
    let port = std::env::var("PORT").unwrap_or("8080".into());
    let l = tokio::net::TcpListener::bind(format!("0.0.0.0:{port}")).await.unwrap();
    println!("Beží na http://0.0.0.0:{port}");
    axum::serve(l, router).await.unwrap();
}
