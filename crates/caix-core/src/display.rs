//! Human-readable formatting for the local report and sharing preview.

pub fn utc_minute(at: f64) -> String {
    const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    let stamp = crate::time::iso(at);
    let (date, clock) = stamp.split_once('T').expect("ISO timestamp");
    let month = date[date.len() - 5..date.len() - 3].parse::<usize>().expect("ISO month");
    let day = date[date.len() - 2..].trim_start_matches('0');
    format!("{} {day}, {} UTC", MONTHS[month - 1], &clock[..5])
}

/// Insert thousands separators in a decimal number already formatted at the desired precision.
pub fn thousands(decimal: &str) -> String {
    let (sign, decimal) = decimal.strip_prefix('-').map_or(("", decimal), |value| ("-", value));
    let digits = decimal.split('.').next().unwrap_or_default();
    let mut out = sign.to_owned();
    for (i, digit) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out.push_str(&decimal[digits.len()..]);
    out
}
