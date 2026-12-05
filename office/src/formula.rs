use std::cmp::Ordering;

#[cfg(not(target_arch = "wasm32"))]
pub type SharedText = std::sync::Arc<str>;
#[cfg(target_arch = "wasm32")]
pub type SharedText = std::rc::Rc<str>;

pub type Pos = (u32, u32); // one-based row and column
#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Blank,
    Number(f64),
    Text(String),
    SharedText(SharedText),
    Bool(bool),
    Error(String),
}
impl Value {
    pub fn display(&self) -> String {
        match self {
            Self::Blank => String::new(),
            Self::Number(n) => n.to_string(),
            Self::Text(s) | Self::Error(s) => s.clone(),
            Self::SharedText(s) => s.to_string(),
            Self::Bool(b) => if *b { "TRUE" } else { "FALSE" }.into(),
        }
    }
    fn number(&self) -> Option<f64> {
        match self {
            Self::Blank => Some(0.0),
            Self::Number(n) => Some(*n),
            Self::Bool(b) => Some(u8::from(*b) as f64),
            Self::Text(s) => s.parse().ok(),
            Self::SharedText(s) => s.parse().ok(),
            Self::Error(_) => None,
        }
    }

    pub fn text(&self) -> Option<&str> {
        match self {
            Self::Text(text) => Some(text),
            Self::SharedText(text) => Some(text),
            _ => None,
        }
    }
}
pub fn address(s: &str) -> Option<Pos> {
    let mut bytes = s.as_bytes();
    bytes = bytes.strip_prefix(b"$").unwrap_or(bytes);
    let mut col = 0;
    while let [letter, rest @ ..] = bytes {
        let letter = letter.to_ascii_uppercase();
        if !letter.is_ascii_uppercase() {
            break;
        }
        col = col * 26 + u32::from(letter - b'A' + 1);
        if col > 16_384 {
            return None;
        }
        bytes = rest;
    }
    let digits = bytes.strip_prefix(b"$").unwrap_or(bytes);
    if col == 0 || !matches!(digits.first(), Some(b'1'..=b'9')) {
        return None;
    }
    let mut row = 0;
    for &digit in digits {
        if !digit.is_ascii_digit() {
            return None;
        }
        row = row * 10 + u32::from(digit - b'0');
        if row > 1_048_576 {
            return None;
        }
    }
    Some((row, col))
}
pub fn label((row, mut col): Pos) -> String {
    let mut chars = Vec::new();
    while col > 0 {
        col -= 1;
        chars.push((b'A' + (col % 26) as u8) as char);
        col /= 26;
    }
    chars.reverse();
    format!("{}{row}", chars.into_iter().collect::<String>())
}
pub fn entered(s: &str) -> Value {
    if s.is_empty() {
        return Value::Blank;
    }
    if let Some(text) = s.strip_prefix('\'') {
        return Value::Text(text.into());
    }
    if s.eq_ignore_ascii_case("true") || s.eq_ignore_ascii_case("false") {
        return Value::Bool(s.eq_ignore_ascii_case("true"));
    }
    let digits = s.trim_start_matches(['-', '+']);
    if !(digits.starts_with('0') && digits.as_bytes().get(1).is_some_and(u8::is_ascii_digit)) {
        if let Ok(n) = s.parse::<f64>() {
            if n.is_finite() {
                return Value::Number(n);
            }
        }
    }
    Value::Text(s.into())
}

#[derive(Clone)]
enum Expr {
    Literal(Value),
    Cell(Option<String>, Pos),
    Range(Option<String>, Pos, Pos),
    Unary(char, Box<Self>),
    Binary(String, Box<Self>, Box<Self>),
    Call(String, Vec<Self>),
}
struct Parser<'a> {
    s: &'a str,
    depth: usize,
    nodes: usize,
}
impl<'a> Parser<'a> {
    fn eat(&mut self, token: &str) -> bool {
        self.s = self.s.trim_start();
        if let Some(rest) = self.s.strip_prefix(token) {
            self.s = rest;
            true
        } else {
            false
        }
    }
    fn word(&mut self) -> Option<String> {
        self.s = self.s.trim_start();
        let len = self
            .s
            .char_indices()
            .find(|(_, c)| !(c.is_alphanumeric() || matches!(c, '_' | '.' | '$')))
            .map(|(i, _)| i)
            .unwrap_or(self.s.len());
        if len == 0 {
            return None;
        }
        let word = self.s[..len].into();
        self.s = &self.s[len..];
        Some(word)
    }
    fn quoted(&mut self, quote: char) -> Option<String> {
        self.s = self.s.strip_prefix(quote)?;
        let mut out = String::new();
        loop {
            let pos = self.s.find(quote)?;
            out.push_str(&self.s[..pos]);
            self.s = &self.s[pos + 1..];
            if !self.s.starts_with(quote) {
                return Some(out);
            }
            out.push(quote);
            self.s = &self.s[1..];
        }
    }
    fn primary(&mut self) -> Option<Expr> {
        self.s = self.s.trim_start();
        if self.eat("(") {
            let e = self.expr(0)?;
            return self.eat(")").then_some(e);
        }
        for op in ['-', '+'] {
            if self.eat(&op.to_string()) {
                return Some(Expr::Unary(op, Box::new(self.expr(7)?)));
            }
        }
        if self.s.starts_with('"') {
            return Some(Expr::Literal(Value::Text(self.quoted('"')?)));
        }
        let first = self.s.chars().next()?;
        if first.is_ascii_digit() || first == '.' {
            let mut end = self
                .s
                .bytes()
                .take_while(|b| b.is_ascii_digit() || *b == b'.')
                .count();
            if matches!(self.s.as_bytes().get(end), Some(b'e' | b'E')) {
                end += 1;
                if matches!(self.s.as_bytes().get(end), Some(b'+' | b'-')) {
                    end += 1
                }
                end += self.s[end..].bytes().take_while(u8::is_ascii_digit).count();
            }
            let n = self.s[..end].parse().ok()?;
            self.s = &self.s[end..];
            return Some(Expr::Literal(Value::Number(n)));
        }
        let word = if first == '\'' {
            self.quoted('\'')?
        } else {
            self.word()?
        };
        if self.eat("(") {
            let mut args = Vec::new();
            if !self.eat(")") {
                loop {
                    args.push(self.expr(0)?);
                    if self.eat(")") {
                        break;
                    }
                    if !(self.eat(",") || self.eat(";")) {
                        return None;
                    }
                }
            }
            return Some(Expr::Call(word.to_ascii_uppercase(), args));
        }
        let (sheet, pos) = if self.eat("!") {
            (Some(word), address(&self.word()?)?)
        } else {
            if word.eq_ignore_ascii_case("TRUE") || word.eq_ignore_ascii_case("FALSE") {
                return Some(Expr::Literal(entered(&word)));
            }
            (None, address(&word)?)
        };
        if self.eat(":") {
            Some(Expr::Range(sheet, pos, address(&self.word()?)?))
        } else {
            Some(Expr::Cell(sheet, pos))
        }
    }
    fn expr(&mut self, min: u8) -> Option<Expr> {
        self.depth += 1;
        self.nodes += 1;
        if self.depth > 60 || self.nodes > 1536 {
            return None;
        }
        let mut left = self.primary()?;
        loop {
            self.s = self.s.trim_start();
            if self.eat("%") {
                left = Expr::Unary('%', Box::new(left));
                continue;
            }
            let Some(&(op, priority)) = [
                ("<=", 1),
                (">=", 1),
                ("<>", 1),
                ("=", 1),
                ("<", 1),
                (">", 1),
                ("&", 2),
                ("+", 3),
                ("-", 3),
                ("*", 4),
                ("/", 4),
                ("^", 6),
            ]
            .iter()
            .find(|(op, p)| *p >= min && self.s.starts_with(op)) else {
                break;
            };
            self.s = &self.s[op.len()..];
            let right = self.expr(priority + 1)?;
            left = Expr::Binary(op.into(), Box::new(left), Box::new(right));
        }
        self.depth -= 1;
        Some(left)
    }
}

fn finite(n: f64) -> Value {
    if n.is_finite() {
        Value::Number(if n == 0.0 { 0.0 } else { n })
    } else {
        Value::Error("#NUM!".into())
    }
}
fn eval(
    e: &Expr,
    lookup: &mut impl FnMut(Option<&str>, Pos) -> Option<Value>,
    depth: usize,
) -> Option<Value> {
    if depth > 100 {
        return None;
    }
    let d = depth + 1;
    Some(match e {
        Expr::Literal(v) => v.clone(),
        Expr::Cell(sheet, p) => lookup(sheet.as_deref(), *p)?,
        Expr::Range(..) => return None,
        Expr::Unary(op, a) => {
            let a = eval(a, lookup, d)?;
            if matches!(a, Value::Error(_)) {
                return Some(a);
            }
            let n = a.number()?;
            finite(match op {
                '-' => -n,
                '%' => n / 100.,
                _ => n,
            })
        }
        Expr::Binary(op, a, b) => {
            let a = eval(a, lookup, d)?;
            let b = eval(b, lookup, d)?;
            if matches!(a, Value::Error(_)) {
                return Some(a);
            }
            if matches!(b, Value::Error(_)) {
                return Some(b);
            }
            match op.as_str() {
                "&" => Value::Text(a.display() + &b.display()),
                "=" | "<>" | "<" | ">" | "<=" | ">=" => {
                    let ord = match (&a, &b) {
                        (Value::Number(x), Value::Number(y)) => x.partial_cmp(y)?,
                        _ => a.display().to_lowercase().cmp(&b.display().to_lowercase()),
                    };
                    Value::Bool(match op.as_str() {
                        "=" => ord.is_eq(),
                        "<>" => !ord.is_eq(),
                        "<" => ord.is_lt(),
                        ">" => ord.is_gt(),
                        "<=" => ord != Ordering::Greater,
                        _ => ord != Ordering::Less,
                    })
                }
                _ => {
                    let x = a.number()?;
                    let y = b.number()?;
                    match op.as_str() {
                        "+" => finite(x + y),
                        "-" => finite(x - y),
                        "*" => finite(x * y),
                        "/" if y == 0. => Value::Error("#DIV/0!".into()),
                        "/" => finite(x / y),
                        "^" => finite(x.powf(y)),
                        _ => return None,
                    }
                }
            }
        }
        Expr::Call(name, args) if name == "IF" && (2..=3).contains(&args.len()) => {
            let cond = eval(&args[0], lookup, d)?;
            if matches!(cond, Value::Error(_)) {
                return Some(cond);
            }
            if cond.number()? != 0. {
                eval(&args[1], lookup, d)?
            } else if args.len() == 3 {
                eval(&args[2], lookup, d)?
            } else {
                Value::Bool(false)
            }
        }
        Expr::Call(name, args) => {
            if !matches!(
                name.as_str(),
                "SUM" | "AVERAGE" | "COUNT" | "MIN" | "MAX" | "ABS" | "ROUND"
            ) {
                return None;
            }
            let mut nums = Vec::new();
            for arg in args {
                if let Expr::Range(sheet, (r1, c1), (r2, c2)) = arg {
                    if u64::from(r1.abs_diff(*r2) + 1) * u64::from(c1.abs_diff(*c2) + 1) > 100_000 {
                        return None;
                    }
                    for r in *r1.min(r2)..=*r1.max(r2) {
                        for c in *c1.min(c2)..=*c1.max(c2) {
                            match lookup(sheet.as_deref(), (r, c))? {
                                Value::Number(n) => nums.push(n),
                                v @ Value::Error(_) if name != "COUNT" => return Some(v),
                                _ => {}
                            }
                        }
                    }
                } else {
                    let v = eval(arg, lookup, d)?;
                    if matches!(v, Value::Error(_)) {
                        if name != "COUNT" {
                            return Some(v);
                        }
                    } else if matches!(arg, Expr::Cell(..)) {
                        if let Value::Number(n) = v {
                            nums.push(n)
                        }
                    } else if let Some(n) = v.number() {
                        nums.push(n)
                    }
                }
            }
            match name.as_str() {
                "SUM" => finite(nums.iter().sum()),
                "COUNT" => Value::Number(nums.len() as f64),
                "AVERAGE" if nums.is_empty() => Value::Error("#DIV/0!".into()),
                "AVERAGE" => finite(nums.iter().sum::<f64>() / nums.len() as f64),
                "MIN" => finite(nums.into_iter().reduce(f64::min).unwrap_or(0.)),
                "MAX" => finite(nums.into_iter().reduce(f64::max).unwrap_or(0.)),
                "ABS" if nums.len() == 1 => finite(nums[0].abs()),
                "ROUND" if nums.len() == 2 => {
                    let scale = 10f64.powf(nums[1].trunc());
                    finite((nums[0] * scale).round() / scale)
                }
                _ => return None,
            }
        }
    })
}
pub fn calculate(
    s: &str,
    mut lookup: impl FnMut(Option<&str>, Pos) -> Option<Value>,
) -> Option<Value> {
    if s.len() > 8192 {
        return None;
    }
    let mut parser = Parser {
        s: s.strip_prefix('=').unwrap_or(s),
        depth: 0,
        nodes: 0,
    };
    let ast = parser.expr(0)?;
    if !parser.s.trim().is_empty() {
        return None;
    }
    eval(&ast, &mut lookup, 0)
}
