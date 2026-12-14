//! The host's doors, as a trait so the whole client can run natively under
//! `cargo test` with a fake. On wasm32, `wasm.rs` provides the real one.

use std::collections::BTreeMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    Get,
    Post,
}

impl Method {
    pub fn as_str(self) -> &'static str {
        match self {
            Method::Get => "GET",
            Method::Post => "POST",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpRequest {
    pub method: Method,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: String,
}

impl HttpResponse {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

/// Every method returns `Err` with a short message when the host refuses a
/// door (capability, sandbox or malformed reply).
pub trait Host {
    fn http(&mut self, request: HttpRequest) -> Result<HttpResponse, String>;
    fn storage_get(&mut self, key: &str) -> Result<Option<String>, String>;
    fn storage_put(&mut self, key: &str, value: &str) -> Result<(), String>;
    fn storage_remove(&mut self, key: &str) -> Result<(), String>;
    /// `len` random bytes as lowercase hex (a host CSPRNG).
    fn random_hex(&mut self, len: usize) -> Result<String, String>;
    /// Opens `url` in the user's browser and waits for the loopback callback;
    /// the parsed query parameters come back as strings.
    fn oauth_loopback(&mut self, url: &str) -> Result<BTreeMap<String, String>, String>;
    /// Opens the manifest's sign-in page in the host's small window and
    /// returns the cookies it set (name to value). The host refuses without
    /// the `web_login` capability and only returns the manifest's names.
    fn web_login(&mut self) -> Result<BTreeMap<String, String>, String>;
    fn log(&mut self, message: &str);
}

/// RFC 7231 IMF-fixdate (`Sun, 06 Nov 1994 08:49:37 GMT`) to Unix seconds.
///
/// The token response's `Date` header is the only clock a sandboxed plugin can
/// read; it is used to record when the access token expires.
pub fn http_date_to_unix(value: &str) -> Option<i64> {
    let (_, rest) = value.split_once(", ")?;
    let mut parts = rest.split(' ');
    let day: i64 = parts.next()?.parse().ok()?;
    let month = match parts.next()? {
        "Jan" => 1,
        "Feb" => 2,
        "Mar" => 3,
        "Apr" => 4,
        "May" => 5,
        "Jun" => 6,
        "Jul" => 7,
        "Aug" => 8,
        "Sep" => 9,
        "Oct" => 10,
        "Nov" => 11,
        "Dec" => 12,
        _ => return None,
    };
    let year: i64 = parts.next()?.parse().ok()?;
    let mut clock = parts.next()?.split(':');
    let hour: i64 = clock.next()?.parse().ok()?;
    let minute: i64 = clock.next()?.parse().ok()?;
    let second: i64 = clock.next()?.parse().ok()?;
    if clock.next().is_some() || parts.next()? != "GMT" {
        return None;
    }
    if !(1..=31).contains(&day) || !(1970..=9999).contains(&year) {
        return None;
    }
    if hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    Some(days_from_civil(year, month, day) * 86_400 + hour * 3_600 + minute * 60 + second)
}

/// Days since 1970-01-01 for a proleptic Gregorian date (Howard Hinnant's
/// algorithm; no floating point, no locale).
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let year_of_era = year - era * 400;
    let shifted_month = (month + 9) % 12;
    let day_of_year = (153 * shifted_month + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn http_dates_parse_to_unix_seconds() {
        assert_eq!(http_date_to_unix("Thu, 01 Jan 1970 00:00:00 GMT"), Some(0));
        assert_eq!(
            http_date_to_unix("Sun, 06 Nov 1994 08:49:37 GMT"),
            Some(784_111_777)
        );
        assert_eq!(
            http_date_to_unix("Wed, 13 Dec 2023 23:59:59 GMT"),
            Some(1_702_511_999)
        );
    }

    #[test]
    fn bad_http_dates_are_rejected() {
        assert_eq!(http_date_to_unix(""), None);
        assert_eq!(http_date_to_unix("Sun, 06 Nov 1994 08:49:37 UTC"), None);
        assert_eq!(http_date_to_unix("Sun, 06 Xxx 1994 08:49:37 GMT"), None);
        assert_eq!(http_date_to_unix("Sun, 32 Nov 1994 08:49:37 GMT"), None);
        assert_eq!(http_date_to_unix("Sun, 06 Nov 1994 25:49:37 GMT"), None);
        assert_eq!(http_date_to_unix("Sun, 06 Nov 1994 08:49 GMT"), None);
        assert_eq!(http_date_to_unix("garbage"), None);
    }

    #[test]
    fn headers_are_case_insensitive() {
        let response = HttpResponse {
            status: 200,
            headers: vec![("Date".into(), "now".into())],
            body: String::new(),
        };
        assert_eq!(response.header("date"), Some("now"));
        assert_eq!(response.header("DATE"), Some("now"));
        assert_eq!(response.header("retry-after"), None);
    }
}
