//! Common spreadsheet display codes. Never evaluate formulas or format expressions.
use super::HashMap;

#[derive(Default)]
pub(super) struct DisplayCodes {
    pub mac_epoch: bool,
    pub custom: HashMap<u32, String>,
}

impl DisplayCodes {
    pub fn render(&self, id: u32, value: f64) -> Option<String> {
        let code = match self.custom.get(&id) {
            Some(code) => code.as_str(),
            None => match id {
                5 | 6 => "$#,##0;($#,##0)",
                7 | 8 => "$#,##0.00;($#,##0.00)",
                9 => "0%",
                10 => "0.00%",
                14 => "mm-dd-yy",
                15 => "d-mmm-yy",
                16 => "d-mmm",
                17 => "mmm-yy",
                22 => "m/d/yy h:mm",
                _ => return None,
            },
        };
        let section = if value < 0.0 {
            code.split(';').nth(1)
        } else if value == 0.0 {
            code.split(';').nth(2)
        } else {
            None
        };
        let raw = section.or_else(|| code.split(';').next())?;
        let mut fmt = String::new();
        let mut chars = raw.chars();
        while let Some(c) = chars.next() {
            match c {
                '[' => {
                    let directive: String = chars.by_ref().take_while(|&c| c != ']').collect();
                    if let Some(currency) = directive.strip_prefix('$') {
                        fmt.push_str(currency.split('-').next()?);
                    } else if !matches!(
                        directive.to_ascii_lowercase().as_str(),
                        "red"
                            | "black"
                            | "blue"
                            | "green"
                            | "white"
                            | "yellow"
                            | "cyan"
                            | "magenta"
                    ) {
                        return None;
                    }
                }
                '\\' => fmt.push(chars.next()?),
                '"' => fmt.extend(chars.by_ref().take_while(|&c| c != '"')),
                '_' | '*' => {
                    chars.next()?;
                }
                _ => fmt.push(c),
            }
        }
        let lower = fmt.to_ascii_lowercase();
        if !fmt.contains(['#', '0']) && (lower.contains('y') || lower.contains('d')) {
            return date(value, self.mac_epoch, lower.trim());
        }
        let percent = fmt.contains('%');
        if !percent
            && !fmt.contains([
                '$', '€', '£', '¥', '₽', '₹', '₴', '₸', '₩', '₺', '₫', '₦', '₪',
            ])
            && ![
                "usd", "eur", "rub", "gbp", "руб", "cad", "cny", "chf", "aud",
            ]
            .iter()
            .any(|s| lower.contains(*s))
        {
            return None;
        }
        let first = fmt.find(['#', '0'])?;
        let last = fmt.rfind(['#', '0'])?;
        let pattern = fmt.get(first..=last)?;
        if !pattern.chars().all(|c| matches!(c, '#' | '0' | '.' | ',')) {
            return None;
        }
        let decimals = pattern.split_once('.').map_or("", |(_, d)| d);
        if decimals.len() > 12 || decimals.contains(['.', ',']) {
            return None;
        }
        let v = value.abs() * if percent { 100.0 } else { 1.0 };
        if !v.is_finite() {
            return None;
        }
        let mut digits = format!("{:.*}", decimals.len(), v);
        for _ in decimals.chars().rev().take_while(|&c| c == '#') {
            if digits.ends_with('0') {
                digits.pop();
            } else {
                break;
            }
        }
        if digits.ends_with('.') {
            digits.pop();
        }
        if pattern.contains(',') {
            let mut pos = digits.find('.').unwrap_or(digits.len());
            while pos > 3 {
                pos -= 3;
                digits.insert(pos, ',');
            }
        }
        let sign = if value < 0.0 && section.is_none() {
            "-"
        } else {
            ""
        };
        Some(format!(
            "{sign}{}{}{}",
            fmt.get(..first)?,
            digits,
            fmt.get(last + 1..)?
        ))
    }
}

fn before_year(year: i64) -> i64 {
    let y = year - 1;
    365 * y + y / 4 - y / 100 + y / 400
}

fn date(value: f64, mac: bool, fmt: &str) -> Option<String> {
    if !(0.0..3_000_000.0).contains(&value) {
        return None;
    }
    let mut days = value.floor() as i64;
    let seconds = if fmt.contains('h') {
        (value.fract() * 86400.0).round() as i64
    } else {
        0
    };
    days += seconds / 86400;
    let (year, month, day) = if !mac && days == 60 {
        (1900, 2, 29)
    } else {
        let absolute = if mac {
            before_year(1904) + days
        } else {
            before_year(1900) + days - 1 - i64::from(days > 60)
        };
        let mut year = absolute * 400 / 146097 + 1;
        while before_year(year) > absolute {
            year -= 1;
        }
        while before_year(year + 1) <= absolute {
            year += 1;
        }
        if year > 9999 {
            return None;
        }
        let feb = if before_year(year + 1) - before_year(year) == 366 {
            29
        } else {
            28
        };
        let mut remaining = absolute - before_year(year);
        let mut month = 1usize;
        for length in [31, feb, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31] {
            if remaining < length {
                break;
            }
            remaining -= length;
            month += 1;
        }
        (year, month, remaining + 1)
    };
    let mut out = String::new();
    let mut chars = fmt.chars().peekable();
    let mut time = false;
    while let Some(c) = chars.next() {
        if !c.is_ascii_alphabetic() {
            out.push(c);
            continue;
        }
        let mut len = 1;
        while chars.peek() == Some(&c) {
            chars.next();
            len += 1;
        }
        let n = match c {
            'y' => {
                if len <= 2 {
                    year % 100
                } else {
                    year
                }
            }
            'd' if len <= 2 => day,
            'm' if time => seconds / 60 % 60,
            'm' if len >= 3 => {
                let name = [
                    "January",
                    "February",
                    "March",
                    "April",
                    "May",
                    "June",
                    "July",
                    "August",
                    "September",
                    "October",
                    "November",
                    "December",
                ]
                .get(month - 1)
                .copied()?;
                out.push_str(if len == 3 { name.get(..3)? } else { name });
                continue;
            }
            'm' => month as i64,
            'h' => {
                time = true;
                seconds / 3600 % 24
            }
            's' => seconds % 60,
            _ => return None,
        };
        out.push_str(&format!("{n:0len$}"));
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn dates_and_amounts() {
        let mut codes = DisplayCodes::default();
        codes.custom.insert(164, "dd.mm.yyyy".into());
        assert_eq!(codes.render(164, 60.0).as_deref(), Some("29.02.1900"));
        assert_eq!(codes.render(164, 61.0).as_deref(), Some("01.03.1900"));
        assert_eq!(codes.render(164, 45292.0).as_deref(), Some("01.01.2024"));
        codes.mac_epoch = true;
        assert_eq!(codes.render(164, 0.0).as_deref(), Some("01.01.1904"));
        assert_eq!(codes.render(10, 0.125).as_deref(), Some("12.50%"));
        assert_eq!(codes.render(7, -1234.5).as_deref(), Some("($1,234.50)"));
        codes.custom.insert(165, "#,##0.00 [$₽-419]".into());
        assert_eq!(codes.render(165, 1234.5).as_deref(), Some("1,234.50 ₽"));
    }
}
