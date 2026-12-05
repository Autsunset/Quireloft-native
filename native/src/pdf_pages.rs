use std::ops::RangeInclusive;

pub fn ranges(input: &str, count: usize) -> Result<Vec<RangeInclusive<usize>>, String> {
    let invalid = || "页码超出范围或格式有误。".to_owned();
    input
        .split([',', '，'])
        .map(|token| {
            let (first, last) = token.split_once(['-', '–']).unwrap_or((token, token));
            let read = |s: &str| s.trim().parse::<usize>().map_err(|_| invalid());
            let (first, last) = (read(first)?, read(last)?);
            if first == 0 || last < first || last > count {
                return Err(invalid());
            }
            Ok(first - 1..=last - 1)
        })
        .collect()
}
