//! `calculator`: exact arithmetic and date arithmetic in Rust, so the model
//! never has to do sums in its head.

use chrono::NaiveDate;
use rig::tool::{Tool, ToolContext, ToolExecutionError};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::{ToolError, schema};

#[derive(Clone, Copy)]
pub struct Calculator;

#[derive(Debug, Deserialize, JsonSchema, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Operation {
    /// Evaluate `expression`.
    Evaluate,
    /// Days from `date` to `other_date` (negative if earlier).
    DaysBetween,
    /// `date` plus `days` (may be negative).
    AddDays,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct CalculatorArgs {
    pub operation: Operation,
    /// Arithmetic expression, e.g. `(12.5 + 7) * 3 / 4`, `2^10`, `sqrt(2)`, `10 % 3`.
    /// Integers are exact (128-bit); a decimal point makes the value floating point.
    #[serde(default)]
    pub expression: Option<String>,
    /// A date, YYYY-MM-DD.
    #[serde(default)]
    pub date: Option<String>,
    /// Second date for days_between, YYYY-MM-DD.
    #[serde(default)]
    pub other_date: Option<String>,
    /// Number of days for add_days.
    #[serde(default)]
    pub days: Option<i64>,
}

#[derive(Debug, Serialize, PartialEq)]
pub struct CalculatorOutput {
    pub result: String,
}

impl Calculator {
    pub const NAME_STR: &'static str = "calculator";
}

impl Tool for Calculator {
    const NAME: &'static str = Self::NAME_STR;
    type Args = CalculatorArgs;
    type Output = CalculatorOutput;
    type Error = ToolError;

    fn description(&self) -> String {
        "Deterministic calculator. operation=evaluate computes an arithmetic expression (+ - * / % ^, \
         parentheses, sqrt, cbrt, ln, log, log10, log2, exp, abs, floor, ceil, round, trunc, min, \
         max, pow, sin, cos, tan, asin, acos, atan, pi, e). Integers are exact; 7/2 is 3.5. \
         operation=days_between and add_days do calendar arithmetic. Use it for every non-trivial \
         calculation instead of computing mentally."
            .to_owned()
    }

    fn parameters(&self) -> serde_json::Value {
        schema::<CalculatorArgs>()
    }

    fn map_error(&self, error: ToolError) -> ToolExecutionError {
        error.into_execution_error()
    }

    async fn call(
        &self,
        _: &mut ToolContext,
        args: CalculatorArgs,
    ) -> Result<CalculatorOutput, ToolError> {
        calculate(&args).map(|result| CalculatorOutput { result })
    }
}

pub fn calculate(args: &CalculatorArgs) -> Result<String, ToolError> {
    match args.operation {
        Operation::Evaluate => {
            let expression = args
                .expression
                .as_deref()
                .ok_or_else(|| ToolError::InvalidArgs("evaluate needs `expression`".to_owned()))?;
            evaluate(expression)
        }
        Operation::DaysBetween => {
            let from = date(args.date.as_deref(), "date")?;
            let to = date(args.other_date.as_deref(), "other_date")?;
            Ok((to - from).num_days().to_string())
        }
        Operation::AddDays => {
            let from = date(args.date.as_deref(), "date")?;
            let days = args
                .days
                .ok_or_else(|| ToolError::InvalidArgs("add_days needs `days`".to_owned()))?;
            from.checked_add_signed(chrono::Duration::days(days))
                .map(|result| result.to_string())
                .ok_or_else(|| ToolError::InvalidArgs("date out of range".to_owned()))
        }
    }
}

/// Evaluate an arithmetic expression and format the result.
pub fn evaluate(expression: &str) -> Result<String, ToolError> {
    expr::evaluate(expression)
        .map(|value| value.to_string())
        .map_err(|error| ToolError::InvalidArgs(format!("cannot evaluate: {error}")))
}

/// A small, closed arithmetic language: numbers, `+ - * / % ^`,
/// parentheses, a fixed list of functions and two constants. No variables,
/// assignment, strings, loops or I/O, so evaluation always terminates, and
/// it is bounded by the input length (2,000 characters) and nesting depth
/// (64).
///
/// Semantics, chosen so that an agent's arithmetic is exact where it can be:
///
/// * Integers are exact 128-bit; overflow is an error, never a wrap.
/// * `a / b` on integers is exact when `b` divides `a` and floating point
///   otherwise (`7 / 2 = 3.5`; the previous evaluator truncated to 3).
/// * `%` on integers is the remainder with the sign of the dividend.
/// * `a ^ b` with integer `a` and integer `0 <= b <= 1000` is exact; other
///   powers are floating point. `^` is right-associative and binds tighter
///   than unary minus: `-2^2 = -4`, `2^3^2 = 512`.
/// * A decimal point or exponent (`1e3`) makes a number floating point
///   (IEEE-754 double). Division by zero and non-finite results are errors.
mod expr {
    use std::fmt;

    const MAX_LENGTH: usize = 2_000;
    const MAX_DEPTH: usize = 64;
    const MAX_EXACT_EXPONENT: i128 = 1_000;

    #[derive(Clone, Copy, Debug, PartialEq)]
    pub enum Value {
        Int(i128),
        Float(f64),
    }

    impl Value {
        fn float(self) -> f64 {
            match self {
                Self::Int(value) => value as f64,
                Self::Float(value) => value,
            }
        }
    }

    impl fmt::Display for Value {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            match self {
                Self::Int(value) => write!(f, "{value}"),
                // Whole floats keep a ".0" so their type stays visible.
                Self::Float(value) if value.fract() == 0.0 && value.abs() < 1e15 => {
                    write!(f, "{value:.1}")
                }
                Self::Float(value) => write!(f, "{value}"),
            }
        }
    }

    pub fn evaluate(input: &str) -> Result<Value, String> {
        if input.len() > MAX_LENGTH {
            return Err(format!(
                "the expression is longer than {MAX_LENGTH} characters"
            ));
        }
        let mut parser = Parser {
            chars: input.chars().collect(),
            at: 0,
            depth: 0,
        };
        let value = parser.expression()?;
        parser.skip_space();
        if parser.at < parser.chars.len() {
            return Err(format!(
                "unexpected `{}` at position {}",
                parser.chars[parser.at],
                parser.at + 1
            ));
        }
        finite(value)
    }

    fn finite(value: Value) -> Result<Value, String> {
        match value {
            Value::Float(float) if !float.is_finite() => {
                Err("the result is not a finite number".to_owned())
            }
            other => Ok(other),
        }
    }

    struct Parser {
        chars: Vec<char>,
        at: usize,
        depth: usize,
    }

    impl Parser {
        fn skip_space(&mut self) {
            while self.chars.get(self.at).is_some_and(|c| c.is_whitespace()) {
                self.at += 1;
            }
        }

        fn peek(&mut self) -> Option<char> {
            self.skip_space();
            self.chars.get(self.at).copied()
        }

        fn eat(&mut self, expected: char) -> bool {
            if self.peek() == Some(expected) {
                self.at += 1;
                true
            } else {
                false
            }
        }

        fn nested<T>(
            &mut self,
            parse: impl FnOnce(&mut Self) -> Result<T, String>,
        ) -> Result<T, String> {
            self.depth += 1;
            if self.depth > MAX_DEPTH {
                return Err(format!(
                    "the expression is nested deeper than {MAX_DEPTH} levels"
                ));
            }
            let result = parse(self);
            self.depth -= 1;
            result
        }

        /// expression := term (('+' | '-') term)*
        fn expression(&mut self) -> Result<Value, String> {
            let mut value = self.term()?;
            loop {
                if self.eat('+') {
                    value = add(value, self.term()?, false)?;
                } else if self.eat('-') {
                    value = add(value, self.term()?, true)?;
                } else {
                    return Ok(value);
                }
            }
        }

        /// term := unary (('*' | '/' | '%') unary)*
        fn term(&mut self) -> Result<Value, String> {
            let mut value = self.unary()?;
            loop {
                if self.eat('*') {
                    value = multiply(value, self.unary()?)?;
                } else if self.eat('/') {
                    value = divide(value, self.unary()?)?;
                } else if self.eat('%') {
                    value = remainder(value, self.unary()?)?;
                } else {
                    return Ok(value);
                }
            }
        }

        /// unary := ('-' | '+') unary | power
        fn unary(&mut self) -> Result<Value, String> {
            if self.eat('-') {
                return self.nested(|parser| negate(parser.unary()?));
            }
            if self.eat('+') {
                return self.nested(Self::unary);
            }
            self.power()
        }

        /// power := primary ('^' unary)?   (right-associative)
        fn power(&mut self) -> Result<Value, String> {
            let base = self.primary()?;
            if self.eat('^') {
                let exponent = self.nested(Self::unary)?;
                return power(base, exponent);
            }
            Ok(base)
        }

        /// primary := number | name '(' arguments ')' | name | '(' expression ')'
        fn primary(&mut self) -> Result<Value, String> {
            match self.peek() {
                Some('(') => {
                    self.at += 1;
                    let value = self.nested(Self::expression)?;
                    if !self.eat(')') {
                        return Err("missing `)`".to_owned());
                    }
                    Ok(value)
                }
                Some(c) if c.is_ascii_digit() || c == '.' => self.number(),
                Some(c) if c.is_ascii_alphabetic() => self.call(),
                Some(c) => Err(format!("unexpected `{c}` at position {}", self.at + 1)),
                None => Err("the expression ended early".to_owned()),
            }
        }

        fn number(&mut self) -> Result<Value, String> {
            let start = self.at;
            let mut float = false;
            while let Some(&c) = self.chars.get(self.at) {
                if c.is_ascii_digit() || c == '_' {
                    self.at += 1;
                } else if c == '.' {
                    float = true;
                    self.at += 1;
                } else if (c == 'e' || c == 'E')
                    && self
                        .chars
                        .get(self.at + 1)
                        .is_some_and(|next| next.is_ascii_digit() || *next == '-' || *next == '+')
                {
                    float = true;
                    self.at += 2;
                } else {
                    break;
                }
            }
            let text: String = self.chars[start..self.at]
                .iter()
                .filter(|c| **c != '_')
                .collect();
            if float {
                text.parse::<f64>()
                    .map(Value::Float)
                    .map_err(|_| format!("`{text}` is not a number"))
            } else {
                text.parse::<i128>().map(Value::Int).map_err(|_| {
                    format!(
                        "`{text}` is too large for an exact integer; write it with a decimal point"
                    )
                })
            }
        }

        fn call(&mut self) -> Result<Value, String> {
            let start = self.at;
            while self
                .chars
                .get(self.at)
                .is_some_and(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == ':')
            {
                self.at += 1;
            }
            let full: String = self.chars[start..self.at].iter().collect();
            let name = full
                .strip_prefix("math::")
                .unwrap_or(&full)
                .to_ascii_lowercase();
            if !self.eat('(') {
                return match name.as_str() {
                    "pi" => Ok(Value::Float(std::f64::consts::PI)),
                    "e" => Ok(Value::Float(std::f64::consts::E)),
                    _ => Err(format!("unknown name `{full}`")),
                };
            }
            let mut arguments = Vec::new();
            if !self.eat(')') {
                loop {
                    arguments.push(self.nested(Self::expression)?);
                    if self.eat(')') {
                        break;
                    }
                    if !self.eat(',') {
                        return Err(format!("expected `,` or `)` in the arguments of `{full}`"));
                    }
                    if arguments.len() >= 64 {
                        return Err("too many arguments".to_owned());
                    }
                }
            }
            apply(&name, &full, &arguments)
        }
    }

    fn add(a: Value, b: Value, subtract: bool) -> Result<Value, String> {
        match (a, b) {
            (Value::Int(a), Value::Int(b)) => {
                let result = if subtract {
                    a.checked_sub(b)
                } else {
                    a.checked_add(b)
                };
                result.map(Value::Int).ok_or_else(overflow)
            }
            (a, b) => finite(Value::Float(if subtract {
                a.float() - b.float()
            } else {
                a.float() + b.float()
            })),
        }
    }

    fn multiply(a: Value, b: Value) -> Result<Value, String> {
        match (a, b) {
            (Value::Int(a), Value::Int(b)) => a.checked_mul(b).map(Value::Int).ok_or_else(overflow),
            (a, b) => finite(Value::Float(a.float() * b.float())),
        }
    }

    fn divide(a: Value, b: Value) -> Result<Value, String> {
        if b.float() == 0.0 {
            return Err("division by zero".to_owned());
        }
        match (a, b) {
            (Value::Int(a), Value::Int(b)) if a.checked_rem(b) == Some(0) => {
                a.checked_div(b).map(Value::Int).ok_or_else(overflow)
            }
            (a, b) => finite(Value::Float(a.float() / b.float())),
        }
    }

    fn remainder(a: Value, b: Value) -> Result<Value, String> {
        if b.float() == 0.0 {
            return Err("remainder by zero".to_owned());
        }
        match (a, b) {
            (Value::Int(a), Value::Int(b)) => a.checked_rem(b).map(Value::Int).ok_or_else(overflow),
            (a, b) => finite(Value::Float(a.float() % b.float())),
        }
    }

    fn negate(value: Value) -> Result<Value, String> {
        match value {
            Value::Int(value) => value.checked_neg().map(Value::Int).ok_or_else(overflow),
            Value::Float(value) => Ok(Value::Float(-value)),
        }
    }

    fn power(base: Value, exponent: Value) -> Result<Value, String> {
        match (base, exponent) {
            (Value::Int(base), Value::Int(exponent))
                if (0..=MAX_EXACT_EXPONENT).contains(&exponent) =>
            {
                let exponent = u32::try_from(exponent).map_err(|_| overflow())?;
                base.checked_pow(exponent)
                    .map(Value::Int)
                    .ok_or_else(overflow)
            }
            (base, exponent) => finite(Value::Float(base.float().powf(exponent.float()))),
        }
    }

    fn overflow() -> String {
        "integer overflow (exact integers are limited to 128 bits); write a number with a decimal point for floating point".to_owned()
    }

    /// Round a float to an exact integer when it fits.
    fn to_int(value: f64) -> Result<Value, String> {
        if value.is_finite() && value.abs() < 1.7e38 {
            Ok(Value::Int(value as i128))
        } else {
            Err("the result is out of the exact integer range".to_owned())
        }
    }

    fn apply(name: &str, full: &str, arguments: &[Value]) -> Result<Value, String> {
        let unary = |f: fn(f64) -> f64| -> Result<Value, String> {
            match arguments {
                [x] => finite(Value::Float(f(x.float()))),
                _ => Err(format!("`{full}` takes one argument")),
            }
        };
        let domain = |ok: bool| -> Result<(), String> {
            if ok {
                Ok(())
            } else {
                Err(format!("`{full}` is undefined for this argument"))
            }
        };
        match name {
            "sqrt" => {
                domain(arguments.first().is_none_or(|x| x.float() >= 0.0))?;
                unary(f64::sqrt)
            }
            "cbrt" => unary(f64::cbrt),
            "ln" => {
                domain(arguments.first().is_none_or(|x| x.float() > 0.0))?;
                unary(f64::ln)
            }
            "log10" => {
                domain(arguments.first().is_none_or(|x| x.float() > 0.0))?;
                unary(f64::log10)
            }
            "log2" => {
                domain(arguments.first().is_none_or(|x| x.float() > 0.0))?;
                unary(f64::log2)
            }
            "log" => match arguments {
                [x] => {
                    domain(x.float() > 0.0)?;
                    finite(Value::Float(x.float().log10()))
                }
                [x, base] => {
                    domain(x.float() > 0.0 && base.float() > 0.0 && base.float() != 1.0)?;
                    finite(Value::Float(x.float().log(base.float())))
                }
                _ => Err("`log` takes one or two arguments (value, base)".to_owned()),
            },
            "exp" => unary(f64::exp),
            "sin" => unary(f64::sin),
            "cos" => unary(f64::cos),
            "tan" => unary(f64::tan),
            "asin" => unary(f64::asin),
            "acos" => unary(f64::acos),
            "atan" => unary(f64::atan),
            "abs" => match arguments {
                [Value::Int(x)] => x.checked_abs().map(Value::Int).ok_or_else(overflow),
                [Value::Float(x)] => Ok(Value::Float(x.abs())),
                _ => Err("`abs` takes one argument".to_owned()),
            },
            "floor" | "ceil" | "round" | "trunc" => match arguments {
                [Value::Int(x)] => Ok(Value::Int(*x)),
                [Value::Float(x)] => to_int(match name {
                    "floor" => x.floor(),
                    "ceil" => x.ceil(),
                    "round" => x.round(),
                    _ => x.trunc(),
                }),
                _ => Err(format!("`{full}` takes one argument")),
            },
            "pow" => match arguments {
                [base, exponent] => power(*base, *exponent),
                _ => Err("`pow` takes two arguments".to_owned()),
            },
            "min" | "max" => {
                let mut values = arguments.iter().copied();
                let first = values
                    .next()
                    .ok_or_else(|| format!("`{full}` needs at least one argument"))?;
                Ok(values.fold(first, |best, value| {
                    let better = if name == "min" {
                        value.float() < best.float()
                    } else {
                        value.float() > best.float()
                    };
                    if better { value } else { best }
                }))
            }
            _ => Err(format!("unknown function `{full}`")),
        }
    }
}

fn date(value: Option<&str>, name: &str) -> Result<NaiveDate, ToolError> {
    let value = value.ok_or_else(|| ToolError::InvalidArgs(format!("`{name}` is required")))?;
    NaiveDate::parse_from_str(value.trim(), "%Y-%m-%d")
        .map_err(|_| ToolError::InvalidArgs(format!("`{name}` must be YYYY-MM-DD, got `{value}`")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn eval_args(expression: &str) -> CalculatorArgs {
        CalculatorArgs {
            operation: Operation::Evaluate,
            expression: Some(expression.to_owned()),
            date: None,
            other_date: None,
            days: None,
        }
    }

    fn eval(expression: &str) -> String {
        calculate(&eval_args(expression)).expect(expression)
    }

    #[test]
    fn evaluates_arithmetic_exactly() {
        assert_eq!(eval("2 + 3 * 4"), "14");
        // Deliberate changes from the previous evaluator (evalexpr):
        // integer powers are exact, and 7/2 no longer truncates to 3.
        assert_eq!(eval("2^10"), "1024");
        assert_eq!(eval("7 / 2"), "3.5");
        assert_eq!(eval("8 / 2"), "4");
        assert_eq!(eval("7.0 / 2"), "3.5");
        assert_eq!(eval("9007199254740993 + 0"), "9007199254740993");
        assert_eq!(eval("2^100"), "1267650600228229401496703205376");
        assert_eq!(eval("123456789 * 987654321"), "121932631112635269");
        assert_eq!(eval("1_000_000 + 1"), "1000001");
    }

    #[test]
    fn precedence_and_associativity() {
        assert_eq!(eval("2 + 3 * 4 - 6 / 3"), "12");
        assert_eq!(eval("(2 + 3) * 4"), "20");
        assert_eq!(eval("10 - 4 - 3"), "3");
        assert_eq!(eval("2^3^2"), "512");
        assert_eq!(eval("-2^2"), "-4");
        assert_eq!(eval("(-2)^2"), "4");
        assert_eq!(eval("2^-1"), "0.5");
        assert_eq!(eval("-7 % 3"), "-1");
        assert_eq!(eval("--3"), "3");
        assert_eq!(eval("100 / 10 / 5"), "2");
    }

    #[test]
    fn floating_point_and_functions() {
        assert_eq!(eval("0.1 + 0.2"), "0.30000000000000004");
        assert_eq!(eval("1e3 + 1"), "1001.0");
        assert_eq!(eval("2.5e-1"), "0.25");
        assert_eq!(eval("sqrt(16)"), "4.0");
        assert_eq!(eval("math::sqrt(2)"), "1.4142135623730951");
        assert_eq!(eval("round(2.5)"), "3");
        assert_eq!(eval("floor(-2.5)"), "-3");
        assert_eq!(eval("ceil(2.1)"), "3");
        assert_eq!(eval("abs(-7)"), "7");
        assert_eq!(eval("min(3, 1.5, 2)"), "1.5");
        assert_eq!(eval("max(3, 10, 2)"), "10");
        assert_eq!(eval("log(1000)"), "3.0");
        assert_eq!(eval("log(8, 2)"), "3.0");
        assert_eq!(eval("ln(e)"), "1.0");
        assert_eq!(eval("pow(3, 4)"), "81");
        assert_eq!(eval("round(pi * 100) / 100"), "3.14");
    }

    #[test]
    fn errors_are_explicit() {
        for (expression, message) in [
            ("1 / 0", "division by zero"),
            ("1.0 / 0.0", "division by zero"),
            ("5 % 0", "remainder by zero"),
            ("sqrt(-1)", "undefined"),
            ("ln(0)", "undefined"),
            ("2^200", "overflow"),
            ("170141183460469231731687303715884105727 + 1", "overflow"),
            ("99999999999999999999999999999999999999999", "too large"),
            ("10.0^400", "not a finite"),
            ("foo(1)", "unknown function"),
            ("x + 1", "unknown name"),
            ("(1 + 2", "missing `)`"),
            ("1 + 2)", "unexpected"),
            ("2 +", "ended early"),
            ("1; 2", "unexpected"),
        ] {
            let error = calculate(&eval_args(expression)).expect_err(expression);
            assert!(error.to_string().contains(message), "{expression}: {error}");
        }
    }

    #[test]
    fn rejects_invalid_expressions() {
        assert!(calculate(&eval_args("2 +")).is_err());
        assert!(calculate(&eval_args(&"1+".repeat(1_500))).is_err());
        // Bounded nesting: deep parentheses and long unary chains are refused,
        // not evaluated by unbounded recursion.
        let deep = format!("{}1{}", "(".repeat(100), ")".repeat(100));
        assert!(
            calculate(&eval_args(&deep))
                .expect_err("deep")
                .to_string()
                .contains("nested")
        );
        assert!(calculate(&eval_args(&"-".repeat(500))).is_err());
        let fits = format!("{}1{}", "(".repeat(30), ")".repeat(30));
        assert_eq!(eval(&fits), "1");
        let missing = CalculatorArgs {
            expression: None,
            ..eval_args("")
        };
        assert!(calculate(&missing).is_err());
    }

    #[test]
    fn date_arithmetic() {
        let args = CalculatorArgs {
            operation: Operation::DaysBetween,
            expression: None,
            date: Some("2024-02-28".to_owned()),
            other_date: Some("2024-03-01".to_owned()),
            days: None,
        };
        assert_eq!(calculate(&args).expect("ok"), "2");
        let args = CalculatorArgs {
            operation: Operation::AddDays,
            days: Some(-1),
            other_date: None,
            ..args
        };
        assert_eq!(calculate(&args).expect("ok"), "2024-02-27");
        let bad = CalculatorArgs {
            date: Some("28/02/2024".to_owned()),
            ..args
        };
        assert!(calculate(&bad).is_err());
    }
}
