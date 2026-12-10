//! Проверка цен: запросы по включённым направлениям, сравнение с прошлым разом,
//! минимумы, история (data/history.jsonl), сводка (data/last_report.txt), state.json.

use crate::api;
use crate::config::{Config, MAX_CHECKS_PER_DAY};
use chrono::{DateTime, Local};
use serde_json::{json, Map, Value};
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::Path;

pub fn load_state(data: &Path) -> Value {
    fs::read_to_string(data.join("state.json"))
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_else(|| json!({}))
}

fn save_state(data: &Path, state: &Value) {
    let path = data.join("state.json");
    let tmp = path.with_extension("json.tmp");
    if fs::write(&tmp, serde_json::to_string_pretty(state).unwrap()).is_ok() {
        let _ = fs::rename(&tmp, &path);
    }
}

pub fn last_check(state: &Value) -> Option<DateTime<Local>> {
    state["last_check"]
        .as_str()
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|t| t.with_timezone(&Local))
}

/// Сколько проверок уже было сегодня.
pub fn checks_today(state: &Value) -> u32 {
    let today = Local::now().format("%Y-%m-%d").to_string();
    if state["checks"]["date"].as_str() == Some(today.as_str()) {
        state["checks"]["count"].as_u64().unwrap_or(0) as u32
    } else {
        0
    }
}

/// Проверка. Отказ, если дневной лимит исчерпан или нет включённых направлений.
pub fn run(cfg: &Config, data: &Path) -> Result<String, String> {
    let mut state = load_state(data);
    let done = checks_today(&state);
    if done >= MAX_CHECKS_PER_DAY {
        return Err(format!("сегодня уже {done} проверки из {MAX_CHECKS_PER_DAY} - лимит"));
    }
    // Плечи направлений туда-обратно: на каждое - один запрос.
    let dirs = cfg.legs();
    if dirs.is_empty() {
        return Err("нет включённых направлений".into());
    }

    let now = Local::now();
    // Счётчик - до запросов: неудачная попытка тоже идёт в лимит.
    state["checks"] = json!({"date": now.format("%Y-%m-%d").to_string(), "count": done + 1});
    save_state(data, &state);

    let mut all = Vec::new();
    let mut errors = Vec::new();
    for (i, d) in dirs.iter().enumerate() {
        if i > 0 {
            std::thread::sleep(std::time::Duration::from_secs(3));
        }
        match api::fares(d, cfg.days_ahead, &cfg.currency) {
            Ok(f) => all.push((format!("{} -> {}", d.from, d.to), f)),
            Err(e) => errors.push(e),
        }
    }
    if all.is_empty() {
        let e = errors.join("; ");
        state["last_error"] = json!({"at": now.to_rfc3339(), "text": e});
        save_state(data, &state);
        return Err(e);
    }

    let prev = state["prices"].as_object().cloned().unwrap_or_default();
    let mut lows = state["lows"].as_object().cloned().unwrap_or_default();
    let mut prices = Map::new();
    let mut history = OpenOptions::new()
        .create(true)
        .append(true)
        .open(data.join("history.jsonl"))
        .map_err(|e| format!("history.jsonl: {e}"))?;

    let mut report = format!("Ryanair, проверка {}\n", now.format("%Y-%m-%d %H:%M"));
    for (title, fares) in &mut all {
        fares.sort_by(|a, b| a.price.total_cmp(&b.price));
        report += &format!("\n{title}: маршрутов {}\n", fares.len());
        for f in fares.iter() {
            let key = format!("{}-{}", f.from, f.to);
            let before = prev.get(&key).and_then(|p| p["price"].as_f64());
            let change = before.map(|p| ((f.price - p) * 100.0).round() / 100.0);
            let old_low = lows.get(&key).and_then(|l| l["price"].as_f64());
            let new_low = old_low.map_or(false, |l| f.price < l - 0.005);
            if old_low.map_or(true, |l| f.price < l - 0.005) {
                lows.insert(
                    key.clone(),
                    json!({"price": f.price, "depart": f.depart, "seen": now.to_rfc3339()}),
                );
            }

            let change_txt = match change {
                None => "новый".to_string(),
                Some(c) if c.abs() < 0.005 => String::new(),
                Some(c) if c < 0.0 => format!("↓ {:.2}", -c),
                Some(c) => format!("↑ {:.2}", c),
            };
            let date = f.depart.replace('T', " ");
            report += &format!(
                "  {}-{} {:<14} -> {:<14} {} {:>7.2} {} {:<9}{}\n",
                f.from,
                f.to,
                f.from_city,
                f.to_city,
                date.get(..16).unwrap_or(&date),
                f.price,
                f.currency,
                change_txt,
                if new_low { " мин." } else { "" },
            );

            prices.insert(
                key,
                json!({
                    "dir": title, "from": f.from, "to": f.to,
                    "from_city": f.from_city, "to_city": f.to_city,
                    "depart": f.depart, "price": f.price, "currency": f.currency,
                    "flight": f.flight, "change": change, "new_low": new_low,
                }),
            );
            let line = json!({
                "checked": now.to_rfc3339(), "from": f.from, "to": f.to,
                "depart": f.depart, "price": f.price, "currency": f.currency, "flight": f.flight,
            });
            let _ = writeln!(history, "{line}");
        }
    }
    for e in &errors {
        report += &format!("\nошибка: {e}\n");
    }

    let _ = fs::write(data.join("last_report.txt"), &report);
    state["last_check"] = json!(now.to_rfc3339());
    state["prices"] = Value::Object(prices);
    state["lows"] = Value::Object(lows);
    state["last_error"] = if errors.is_empty() {
        Value::Null
    } else {
        json!({"at": now.to_rfc3339(), "text": errors.join("; ")})
    };
    save_state(data, &state);
    Ok(report)
}

/// История цен маршрута: [{checked, depart, price, currency}].
pub fn history(data: &Path, from: &str, to: &str) -> Value {
    let Ok(file) = fs::File::open(data.join("history.jsonl")) else {
        return json!([]);
    };
    let list: Vec<Value> = BufReader::new(file)
        .lines()
        .map_while(Result::ok)
        .filter_map(|l| serde_json::from_str::<Value>(&l).ok())
        .filter(|v| v["from"] == from && v["to"] == to)
        .map(|v| json!({"checked": v["checked"], "depart": v["depart"], "price": v["price"], "currency": v["currency"]}))
        .collect();
    Value::Array(list)
}
