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
    /// Arithmetic expression, e.g. `(12.5 + 7) * 3 / 4`, `2^10`, `math::sqrt(2)`, `10 % 3`.
    /// Integers are exact 64-bit; a decimal point makes the value floating point.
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
         parentheses, math::sqrt, math::ln, math::abs, floor, round, ceil, min, max). \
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

pub fn evaluate(expression: &str) -> Result<String, ToolError> {
    if expression.len() > 2_000 {
        return Err(ToolError::InvalidArgs("expression is too long".to_owned()));
    }
    // evalexpr has no assignment side effects across calls and no I/O; it
    // only evaluates the expression.
    let value = evalexpr::eval(expression)
        .map_err(|error| ToolError::InvalidArgs(format!("cannot evaluate: {error}")))?;
    Ok(match value {
        evalexpr::Value::Float(float)
            if float.is_finite() && float.fract() == 0.0 && float.abs() < 1e15 =>
        {
            format!("{float:.1}")
        }
        other => other.to_string(),
    })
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

    #[test]
    fn evaluates_arithmetic_exactly() {
        assert_eq!(calculate(&eval_args("2 + 3 * 4")).expect("ok"), "14");
        assert_eq!(calculate(&eval_args("2^10")).expect("ok"), "1024.0");
        assert_eq!(calculate(&eval_args("7 / 2")).expect("ok"), "3");
        assert_eq!(calculate(&eval_args("7.0 / 2")).expect("ok"), "3.5");
        assert_eq!(
            calculate(&eval_args("9007199254740993 + 0")).expect("ok"),
            "9007199254740993"
        );
    }

    #[test]
    fn rejects_invalid_expressions() {
        assert!(calculate(&eval_args("2 +")).is_err());
        assert!(calculate(&eval_args(&"1+".repeat(1_500))).is_err());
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
