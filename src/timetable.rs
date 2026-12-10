//! Расписание: все рейсы по дням (без цен), раз в неделю.
//!
//! Источник - services-api.ryanair.com/timtbl/3/schedules/<FROM>/<TO>/years/<Y>/months/<M>:
//! запрос на пару аэропортов и календарный месяц. Пары берутся из включённых направлений
//! (страна -> все её аэропорты) и реальных маршрутов (кеш маршрутов, тоже 7 дней).
//! Кеш - data/cache/timetable.json, у каждой записи (пара, месяц) своё время загрузки;
//! устаревшие через 7 дней и недостающие (новое направление) догружаются с паузой 2 с.
//! При ошибке сети догрузка останавливается и повторяется не раньше чем через час.

use crate::api;
use crate::config::{is_country, Config};
use chrono::{DateTime, Datelike, Duration, Local, NaiveDate};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

const TIMETABLE: &str = "https://services-api.ryanair.com/timtbl/3/schedules";
const MAX_AGE_DAYS: i64 = 7;
const PAUSE: std::time::Duration = std::time::Duration::from_secs(2);

#[derive(Default)]
pub struct Status {
    pub running: AtomicBool,
    /// Что сейчас грузится: «Расписание» или «Цены по дням» (dayprices.rs)
    pub phase: Mutex<&'static str>,
    /// (сделано, всего) в текущей догрузке
    pub progress: Mutex<(usize, usize)>,
    pub error: Mutex<Option<String>>,
    pub retry_after: Mutex<Option<DateTime<Local>>>,
    /// Настройки поменялись или нажали «Загрузить сейчас» - бросить текущую догрузку
    /// и начать заново с нынешними настройками (загруженное остаётся в кеше).
    pub restart: AtomicBool,
    /// Когда началась текущая фаза - чтобы оценить, сколько осталось.
    pub started: Mutex<Option<DateTime<Local>>>,
    /// Сколько запросов будет в следующей фазе (цены по дням после расписания).
    pub next_total: Mutex<usize>,
}

/// Секунд на запрос, пока своей скорости ещё не намерили: пауза 2 с + ответ.
const GUESS_PER_REQUEST: f64 = 2.6;

impl Status {
    pub(crate) fn begin(&self, phase: &'static str, total: usize, next: usize) {
        *self.phase.lock().unwrap() = phase;
        *self.progress.lock().unwrap() = (0, total);
        *self.next_total.lock().unwrap() = next;
        *self.started.lock().unwrap() = Some(Local::now());
    }

    pub(crate) fn interrupted(&self) -> bool {
        self.restart.load(Ordering::SeqCst)
    }

    /// Примерно сколько секунд до конца догрузки (эта фаза и следующая).
    fn eta_secs(&self) -> Option<u64> {
        if !self.running.load(Ordering::Relaxed) || *self.phase.lock().unwrap() == "Маршруты" {
            return None;
        }
        let (done, total) = *self.progress.lock().unwrap();
        let next = *self.next_total.lock().unwrap();
        let per = match *self.started.lock().unwrap() {
            Some(s) if done >= 3 => (Local::now() - s).num_milliseconds() as f64 / 1000.0 / done as f64,
            _ => GUESS_PER_REQUEST,
        };
        Some((((total.saturating_sub(done) + next) as f64) * per).round() as u64)
    }
}

fn cache_path(data: &Path) -> std::path::PathBuf {
    data.join("cache").join("timetable.json")
}

fn load(data: &Path) -> Map<String, Value> {
    fs::read_to_string(cache_path(data))
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

fn save(data: &Path, cache: &Map<String, Value>) {
    let path = cache_path(data);
    let _ = fs::create_dir_all(path.parent().unwrap());
    let tmp = path.with_extension("json.tmp");
    if fs::write(&tmp, Value::Object(cache.clone()).to_string()).is_ok() {
        let _ = fs::rename(&tmp, &path);
    }
}

/// Код аэропорта -> (страна, название).
pub(crate) fn airport_map(airports: &Value) -> HashMap<String, (String, String)> {
    airports
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|x| {
                    Some((
                        x["code"].as_str()?.to_string(),
                        (
                            x["country"].as_str().unwrap_or("").to_string(),
                            x["name"].as_str().unwrap_or("").to_string(),
                        ),
                    ))
                })
                .collect()
        })
        .unwrap_or_default()
}

fn matches(code: &str, place: &str, map: &HashMap<String, (String, String)>) -> bool {
    if is_country(place) {
        map.get(code).map_or(false, |(c, _)| c == place)
    } else {
        code == place
    }
}

/// Ярлык плеча для пары аэропортов ("ie -> pl" или обратное "pl -> ie") - первое подходящее
/// плечо включённых направлений туда-обратно.
fn dir_of(cfg: &Config, from: &str, to: &str, map: &HashMap<String, (String, String)>) -> Option<String> {
    cfg.legs()
        .into_iter()
        .find(|d| matches(from, &d.from, map) && matches(to, &d.to, map))
        .map(|d| format!("{} -> {}", d.from, d.to))
}

/// Месяцы окна: сегодня .. +days_ahead.
pub(crate) fn months(days_ahead: i64) -> Vec<(i32, u32)> {
    let today = Local::now().date_naive();
    let end = today + Duration::days(days_ahead);
    let mut out = Vec::new();
    let mut d = today.with_day(1).unwrap();
    while d <= end {
        out.push((d.year(), d.month()));
        d = if d.month() == 12 {
            NaiveDate::from_ymd_opt(d.year() + 1, 1, 1).unwrap()
        } else {
            NaiveDate::from_ymd_opt(d.year(), d.month() + 1, 1).unwrap()
        };
    }
    out
}

/// Пары аэропортов включённых направлений по реальным маршрутам (может сходить на сайт).
pub(crate) fn pairs(cfg: &Config, data: &Path) -> Result<Vec<(String, String)>, String> {
    let airports = api::airports(data)?;
    let map = airport_map(&airports);
    let mut out: Vec<(String, String)> = Vec::new();
    for d in &cfg.legs() {
        let froms: Vec<String> = if is_country(&d.from) {
            let mut v: Vec<String> =
                map.iter().filter(|(_, (c, _))| *c == d.from).map(|(k, _)| k.clone()).collect();
            v.sort();
            v
        } else {
            vec![d.from.clone()]
        };
        for a in froms {
            let was_fresh = api::routes_fresh(data, &a);
            let routes = api::routes(data, &a)?;
            if !was_fresh {
                std::thread::sleep(PAUSE);
            }
            for to in routes.as_array().into_iter().flatten().filter_map(|r| r.as_str()) {
                if matches(to, &d.to, &map) && !out.iter().any(|(f, t)| *f == a && t == to) {
                    out.push((a.clone(), to.to_string()));
                }
            }
        }
    }
    Ok(out)
}

fn stale(entry: Option<&Value>) -> bool {
    entry
        .and_then(|e| e["fetched"].as_str())
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map_or(true, |t| Local::now().signed_duration_since(t) > Duration::days(MAX_AGE_DAYS))
}

/// Догрузить недостающее и устаревшее. Возвращает, сколько запросов расписания сделано.
pub fn refresh(cfg: &Config, data: &Path, st: &Status) -> Result<usize, String> {
    let mut cache = load(data);
    st.begin("Маршруты", 0, 0);
    let pairs = pairs(cfg, data)?;
    let need: Vec<(String, String, i32, u32)> = pairs
        .iter()
        .flat_map(|(f, t)| months(cfg.days_ahead).into_iter().map(move |(y, m)| (f.clone(), t.clone(), y, m)))
        .filter(|(f, t, y, m)| stale(cache.get(&format!("{f}-{t}|{y}-{m:02}"))))
        .collect();
    st.begin("Расписание", need.len(), crate::dayprices::stale_count(cfg, data, &pairs));
    if need.is_empty() {
        return Ok(0);
    }
    println!("расписание: загружаю {} (пара, месяц)", need.len());

    for (i, (f, t, y, m)) in need.iter().enumerate() {
        if i > 0 {
            std::thread::sleep(PAUSE);
        }
        if st.interrupted() {
            save(data, &cache);
            return Ok(i);
        }
        let url = format!("{TIMETABLE}/{f}/{t}/years/{y}/months/{m}");
        let v = match api::get_opt_retry(&url) {
            Ok(v) => v,
            Err(e) => {
                save(data, &cache);
                return Err(format!("расписание {f}-{t} {y}-{m:02}: {e}"));
            }
        };
        let mut flights = Vec::new();
        if let Some(v) = v {
            for day in v["days"].as_array().into_iter().flatten() {
                let Some(dn) = day["day"].as_u64() else { continue };
                for fl in day["flights"].as_array().into_iter().flatten() {
                    flights.push(json!({
                        "day": dn,
                        "flight": format!("{}{}", fl["carrierCode"].as_str().unwrap_or("FR"),
                                          fl["number"].as_str().unwrap_or("")),
                        "dep": fl["departureTime"], "arr": fl["arrivalTime"],
                    }));
                }
            }
        }
        cache.insert(
            format!("{f}-{t}|{y}-{m:02}"),
            json!({"fetched": Local::now().to_rfc3339(), "flights": flights}),
        );
        *st.progress.lock().unwrap() = (i + 1, need.len());
        if (i + 1) % 10 == 0 {
            save(data, &cache);
        }
    }
    save(data, &cache);
    println!("расписание: готово");
    Ok(need.len())
}

/// Все рейсы окна (сегодня .. +days_ahead) по включённым направлениям, с ценой,
/// если этот рейс - самый дешёвый на маршруте по последней проверке. Без сети.
pub fn flights(cfg: &Config, data: &Path, state: &Value) -> Value {
    let map = api::airports_cached(data).map(|a| airport_map(&a)).unwrap_or_default();
    let city = |c: &str| map.get(c).map(|(_, n)| n.clone()).unwrap_or_default();
    let today = Local::now().date_naive();
    let end = today + Duration::days(cfg.days_ahead);
    let prices = state["prices"].as_object().cloned().unwrap_or_default();
    let day_prices = crate::dayprices::load(data);
    let mut used = std::collections::HashSet::new();
    let mut out = Vec::new();

    for (key, entry) in load(data) {
        let Some((pair, ym)) = key.split_once('|') else { continue };
        let Some((from, to)) = pair.split_once('-') else { continue };
        let Some(dir) = dir_of(cfg, from, to, &map) else { continue };
        let Some((y, m)) = ym.split_once('-') else { continue };
        let (Ok(y), Ok(m)) = (y.parse::<i32>(), m.parse::<u32>()) else { continue };
        let fare = prices.get(pair);
        for fl in entry["flights"].as_array().into_iter().flatten() {
            let Some(date) = NaiveDate::from_ymd_opt(y, m, fl["day"].as_u64().unwrap_or(0) as u32) else {
                continue;
            };
            if date < today || date > end {
                continue;
            }
            let date_s = date.format("%Y-%m-%d").to_string();
            let dep = fl["dep"].as_str().unwrap_or("");
            let mut item = json!({
                "dir": dir, "from": from, "to": to, "from_city": city(from), "to_city": city(to),
                "date": date_s, "dep": dep, "arr": fl["arr"], "flight": fl["flight"],
            });
            // Цена дня (dayprices) - у рейса, который в этот день самый дешёвый на паре.
            if let Some((d, fetched)) = crate::dayprices::lookup(&day_prices, pair, &date_s) {
                if d["dep"].as_str() == Some(dep) {
                    for k in ["price", "currency", "change", "sold_out"] {
                        item[k] = d[k].clone();
                    }
                    item["price_at"] = fetched.clone();
                }
            }
            // Самая дешёвая цена на маршруте за весь период (проверка цен) - свежее и с минимумом.
            if let Some(p) = fare {
                if p["depart"].as_str() == Some(&format!("{date_s}T{dep}:00")) {
                    for k in ["price", "currency", "change", "new_low"] {
                        item[k] = p[k].clone();
                    }
                    used.insert(pair.to_string());
                }
            }
            out.push(item);
        }
    }

    // Цены без расписания (расписание ещё не загружено) - тоже показываем.
    for (pair, p) in &prices {
        if used.contains(pair) {
            continue;
        }
        let (Some(from), Some(to), Some(depart)) = (p["from"].as_str(), p["to"].as_str(), p["depart"].as_str())
        else {
            continue;
        };
        let Some(dir) = dir_of(cfg, from, to, &map) else { continue };
        let date = depart.get(..10).unwrap_or("");
        if NaiveDate::parse_from_str(date, "%Y-%m-%d").map_or(true, |d| d < today || d > end) {
            continue;
        }
        out.push(json!({
            "dir": dir, "from": from, "to": to, "from_city": p["from_city"], "to_city": p["to_city"],
            "date": date, "dep": depart.get(11..16).unwrap_or(""), "arr": null, "flight": p["flight"],
            "price": p["price"], "currency": p["currency"], "change": p["change"], "new_low": p["new_low"],
        }));
    }
    Value::Array(out)
}

/// Есть ли в кеше (ключи "DUB-KRK|2026-12") хоть одна пара этого плеча.
fn leg_cached(cache: &Map<String, Value>, from: &str, to: &str, map: &HashMap<String, (String, String)>) -> bool {
    cache.keys().any(|k| {
        k.split_once('|')
            .and_then(|(pair, _)| pair.split_once('-'))
            .map_or(false, |(f, t)| matches(f, from, map) && matches(t, to, map))
    })
}

/// Сводка для страницы: сколько записей, самая старая загрузка, идёт ли догрузка,
/// сколько примерно осталось, какие плечи ещё не загружены.
pub fn status_json(cfg: &Config, data: &Path, st: &Status) -> Value {
    let cache = load(data);
    let day_prices = crate::dayprices::load(data);
    let map = api::airports_cached(data).map(|a| airport_map(&a)).unwrap_or_default();
    let oldest = cache.values().filter_map(|e| e["fetched"].as_str()).min().map(|s| s.to_string());
    let (done, total) = *st.progress.lock().unwrap();
    let legs: Vec<Value> = cfg
        .legs()
        .iter()
        .map(|d| {
            json!({
                "leg": format!("{} -> {}", d.from, d.to),
                "schedule": leg_cached(&cache, &d.from, &d.to, &map),
                "prices": leg_cached(&day_prices, &d.from, &d.to, &map),
            })
        })
        .collect();
    json!({
        "entries": cache.len(),
        "oldest": oldest,
        "running": st.running.load(Ordering::Relaxed),
        "done": done, "total": total,
        "next_total": *st.next_total.lock().unwrap(),
        "eta_secs": st.eta_secs(),
        "phase": *st.phase.lock().unwrap(),
        "prices_at": day_prices.values()
            .filter_map(|e| e["fetched"].as_str()).max().map(|s| s.to_string()),
        "error": *st.error.lock().unwrap(),
        "retry_after": st.retry_after.lock().unwrap().map(|t| t.to_rfc3339()),
        "legs": legs,
    })
}
