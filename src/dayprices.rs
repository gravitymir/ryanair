//! Цены по дням: цена «от» (самый дешёвый билет) самого дешёвого рейса каждого дня
//! по каждой паре аэропортов, раз в день.
//!
//! Источник - services-api.ryanair.com/farfnd/v4/oneWayFares/<FROM>/<TO>/cheapestPerDay:
//! запрос на пару и календарный месяц. Пары и месяцы - те же, что у расписания.
//! Кеш - data/cache/dayprices.json: (пара, месяц) -> время загрузки и цены по датам.
//! Запись устаревает после первой проверки дня (check_at[0]) - так за день грузится один раз,
//! а если ПК был выключен, догрузится после запуска.
//! Память: каждое изменение цены (и новая цена) дописывается в data/dayprices_history.jsonl -
//! только изменения, поэтому файл растёт медленно.

use crate::api;
use crate::config::Config;
use crate::timetable::{self, Status};
use chrono::{DateTime, Duration, Local, TimeZone};
use serde_json::{json, Map, Value};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;

const URL: &str = "https://services-api.ryanair.com/farfnd/v4/oneWayFares";
const PAUSE: std::time::Duration = std::time::Duration::from_secs(2);

fn cache_path(data: &Path) -> std::path::PathBuf {
    data.join("cache").join("dayprices.json")
}

pub fn load(data: &Path) -> Map<String, Value> {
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

/// С какого момента загруженное считается устаревшим: первая проверка сегодня,
/// а если она ещё не наступила - первая проверка вчера.
fn threshold(cfg: &Config, now: DateTime<Local>) -> DateTime<Local> {
    let t = cfg.check_at[0];
    let today = now.date_naive();
    for day in [today, today - Duration::days(1)] {
        if let Some(slot) = Local.from_local_datetime(&day.and_time(t)).earliest() {
            if slot <= now {
                return slot;
            }
        }
    }
    now - Duration::days(1)
}

fn stale(entry: Option<&Value>, since: DateTime<Local>) -> bool {
    entry
        .and_then(|e| e["fetched"].as_str())
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map_or(true, |t| t < since)
}

/// Что пора загрузить: (откуда, куда, год, месяц).
fn need(cfg: &Config, cache: &Map<String, Value>, pairs: &[(String, String)]) -> Vec<(String, String, i32, u32)> {
    let since = threshold(cfg, Local::now());
    pairs
        .iter()
        .flat_map(|(f, t)| {
            timetable::months(cfg.days_ahead).into_iter().map(move |(y, m)| (f.clone(), t.clone(), y, m))
        })
        .filter(|(f, t, y, m)| stale(cache.get(&format!("{f}-{t}|{y}-{m:02}")), since))
        .collect()
}

/// Сколько запросов цен по дням понадобится - для оценки времени, пока грузится расписание.
pub fn stale_count(cfg: &Config, data: &Path, pairs: &[(String, String)]) -> usize {
    need(cfg, &load(data), pairs).len()
}

/// Догрузить устаревшее. Возвращает число запросов.
pub fn refresh(cfg: &Config, data: &Path, st: &Status) -> Result<usize, String> {
    let mut cache = load(data);
    let pairs = timetable::pairs(cfg, data)?;
    let need = need(cfg, &cache, &pairs);
    st.begin("Цены по дням", need.len(), 0);
    if need.is_empty() {
        return Ok(0);
    }
    println!("цены по дням: загружаю {} (пара, месяц)", need.len());

    let mut history = OpenOptions::new()
        .create(true)
        .append(true)
        .open(data.join("dayprices_history.jsonl"))
        .map_err(|e| format!("dayprices_history.jsonl: {e}"))?;

    for (i, (f, t, y, m)) in need.iter().enumerate() {
        if i > 0 {
            std::thread::sleep(PAUSE);
        }
        if st.interrupted() {
            save(data, &cache);
            return Ok(i);
        }
        let url = format!(
            "{URL}/{f}/{t}/cheapestPerDay?outboundMonthOfDate={y}-{m:02}-01&currency={}",
            cfg.currency
        );
        let v = match api::get_opt_retry(&url) {
            Ok(v) => v,
            Err(e) => {
                save(data, &cache);
                return Err(format!("цены {f}-{t} {y}-{m:02}: {e}"));
            }
        };
        let key = format!("{f}-{t}|{y}-{m:02}");
        let old = cache.get(&key).map(|e| e["days"].clone()).unwrap_or(Value::Null);
        let now = Local::now().to_rfc3339();
        let mut days = Map::new();
        for d in v.as_ref().and_then(|v| v["outbound"]["fares"].as_array()).into_iter().flatten() {
            let Some(date) = d["day"].as_str() else { continue };
            let sold_out = d["soldOut"].as_bool().unwrap_or(false);
            let price = d["price"]["value"].as_f64();
            if price.is_none() && !sold_out {
                continue; // в этот день рейсов нет
            }
            let dep = d["departureDate"].as_str().and_then(|s| s.get(11..16)).unwrap_or("");
            let old_price = old[date]["price"].as_f64();
            let change = match (price, old_price) {
                (Some(p), Some(o)) => Some(((p - o) * 100.0).round() / 100.0),
                _ => old[date]["change"].as_f64(), // не сравнить - оставляем прошлое изменение
            };
            let changed = price != old_price || old[date].is_null();
            days.insert(
                date.to_string(),
                json!({
                    "price": price, "currency": d["price"]["currencyCode"], "dep": dep,
                    "sold_out": sold_out,
                    "change": if price == old_price { old[date]["change"].clone() } else { json!(change) },
                }),
            );
            if changed {
                let line = json!({"checked": now, "from": f, "to": t, "date": date, "dep": dep,
                                  "price": price, "sold_out": sold_out});
                let _ = writeln!(history, "{line}");
            }
        }
        cache.insert(key, json!({"fetched": now, "days": days}));
        *st.progress.lock().unwrap() = (i + 1, need.len());
        if (i + 1) % 10 == 0 {
            save(data, &cache);
        }
    }
    save(data, &cache);
    println!("цены по дням: готово");
    Ok(need.len())
}

/// Цена дня для пары: (запись дня {price, currency, dep, sold_out, change}, время загрузки).
pub fn lookup<'a>(cache: &'a Map<String, Value>, pair: &str, date: &str) -> Option<(&'a Value, &'a Value)> {
    let ym = date.get(..7)?;
    let entry = cache.get(&format!("{pair}|{ym}"))?;
    let day = entry["days"].get(date)?;
    Some((day, &entry["fetched"]))
}
