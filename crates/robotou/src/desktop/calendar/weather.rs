//! Opt-in weather. Only the manually entered city goes to the geocoder.
use super::{Duration, Instant, JoinHandle};
use serde_json::Value;

#[derive(Default)]
pub(super) struct Weather {
    city: String,
    next: Option<Instant>,
    worker: Option<JoinHandle<(String, Option<String>)>>,
    label: String,
}

impl Weather {
    pub fn configure(&mut self, city: &str) {
        let city = city.trim();
        if self.city != city {
            self.city = city.to_owned();
            self.label.clear();
            self.next = None;
        }
    }
    pub fn poll(&mut self) -> &str {
        if self.worker.as_ref().is_some_and(|job| job.is_finished()) {
            if let Ok((city, result)) = self.worker.take().unwrap().join() {
                if self.city == city {
                    self.label = result.unwrap_or_else(|| "—".into());
                }
            }
        }
        if !self.city.is_empty()
            && self.worker.is_none()
            && self.next.is_none_or(|at| Instant::now() >= at)
        {
            let city = self.city.clone();
            self.next = Some(Instant::now() + Duration::from_secs(1800));
            self.worker = Some(std::thread::spawn(move || {
                let result = fetch(&city);
                (city, result)
            }));
            if self.label.is_empty() {
                self.label = "…".into();
            }
        }
        &self.label
    }
}

fn fetch(city: &str) -> Option<String> {
    let agent = ureq::Agent::new_with_config(
        ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(6)))
            .max_redirects(0)
            .build(),
    );
    let get = |url: &str| -> Option<Value> {
        agent
            .get(url)
            .call()
            .ok()?
            .body_mut()
            .with_config()
            .limit(64 * 1024)
            .read_json()
            .ok()
    };
    let mut url = url::Url::parse("https://geocoding-api.open-meteo.com/v1/search").ok()?;
    url.query_pairs_mut()
        .append_pair("name", city)
        .append_pair("count", "1");
    let geo = get(url.as_str())?;
    let place = &geo["results"][0];
    let lat = place["latitude"].as_f64()?;
    let lon = place["longitude"].as_f64()?;
    let data=get(&format!("https://api.open-meteo.com/v1/forecast?latitude={lat}&longitude={lon}&current=temperature_2m,weather_code"))?;
    display(&data["current"])
}

fn display(current: &Value) -> Option<String> {
    let temp = current["temperature_2m"].as_f64()?;
    let icon = match current["weather_code"].as_i64()? {
        0 | 1 => "☀",
        2 | 3 => "☁",
        45 | 48 => "≋",
        71..=77 | 85 | 86 => "❄",
        95..=99 => "ϟ",
        51..=67 | 80..=82 => "☂",
        _ => "·",
    };
    Some(format!("{icon} {temp:.0}°C"))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn disabled_weather_never_starts_a_request() {
        let mut weather = Weather::default();
        assert_eq!(weather.poll(), "");
        assert!(weather.worker.is_none());
        assert_eq!(
            display(&serde_json::json!({"weather_code":0,"temperature_2m":19.7})).as_deref(),
            Some("☀ 20°C")
        );
        assert!(display(&Value::Null).is_none());
    }
}
