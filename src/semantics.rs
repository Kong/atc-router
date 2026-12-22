use crate::ast::{BinaryOperator, Expression, LogicalExpression, Span, Type, Value};
use crate::parser::Rule;
use crate::schema::Schema;
use pest::error::{Error as PestError, ErrorVariant};
use std::collections::HashMap;
use std::fmt;

/// A semantic error together with the location of the offending code.
///
/// `Display` prints the message only. Use [`ValidationError::to_pest_error`]
/// to render it with the source line and a position marker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ValidationError {
    pub message: String,
    pub span: Span,
}

impl ValidationError {
    /// Builds a pest error that points at [`Self::span`] in `source`.
    ///
    /// `source` must be the text the expression was parsed from.
    pub fn to_pest_error(&self, source: &str) -> PestError<Rule> {
        let span = pest::Span::new(source, self.span.start, self.span.end)
            .expect("span does not belong to the given source");

        PestError::new_from_span(
            ErrorVariant::CustomError {
                message: self.message.clone(),
            },
            span,
        )
    }
}

impl fmt::Display for ValidationError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ValidationError {}

type ValidationResult = Result<(), ValidationError>;
type ValidationHashMap = HashMap<String, usize>;

pub trait Validate {
    fn validate(&self, schema: &Schema) -> ValidationResult;
}

pub trait FieldCounter {
    fn add_to_counter(&self, map: &mut ValidationHashMap);
    fn remove_from_counter(&self, map: &mut ValidationHashMap);
}

impl FieldCounter for Expression {
    fn add_to_counter(&self, map: &mut ValidationHashMap) {
        use Expression::{Logical, Predicate};
        use LogicalExpression::{And, Not, Or};

        match self {
            Logical(l) => match l.as_ref() {
                And(l, r) | Or(l, r) => {
                    l.add_to_counter(map);
                    r.add_to_counter(map);
                }
                Not(r) => {
                    r.add_to_counter(map);
                }
            },
            Predicate(p) => {
                *map.entry(p.lhs.var_name.clone()).or_default() += 1;
            }
        }
    }

    fn remove_from_counter(&self, map: &mut ValidationHashMap) {
        use Expression::{Logical, Predicate};
        use LogicalExpression::{And, Not, Or};

        match self {
            Logical(l) => match l.as_ref() {
                And(l, r) | Or(l, r) => {
                    l.remove_from_counter(map);
                    r.remove_from_counter(map);
                }
                Not(r) => {
                    r.remove_from_counter(map);
                }
            },
            Predicate(p) => {
                let val = map.get_mut(&p.lhs.var_name).unwrap();
                *val -= 1;

                if *val == 0 {
                    assert!(map.remove(&p.lhs.var_name).is_some());
                }
            }
        }
    }
}

fn raise_err(msg: &str, span: Span) -> ValidationResult {
    Err(ValidationError {
        message: msg.to_string(),
        span,
    })
}

const MSG_UNKNOWN_LHS: &str = "Unknown LHS field";
const MSG_TYPE_MISMATCH_LHS_RHS: &str = "Type mismatch between the LHS and RHS values of predicate";
const MSG_LOWER_ONLY_FOR_STRING: &str =
    "lower-case transformation function only supported with String type fields";
const MSG_REGEX_ONLY_FOR_STRING: &str = "Regex operators only supports string operands";
const MSG_PREFIX_POSTFIX_ONLY_FOR_STRING: &str =
    "Prefix/Postfix operators only supports string operands";
const MSG_ONLY_FOR_INT: &str =
    "Greater/GreaterOrEqual/Less/LessOrEqual operators only supports integer operands";
const MSG_ONLY_FOR_CIDR: &str = "In/NotIn operators only supports IP in CIDR";
const MSG_CONTAINS_ONLY_FOR_CIDR: &str = "Contains operator only supports string operands";

impl Validate for Expression {
    fn validate(&self, schema: &Schema) -> ValidationResult {
        use Expression::{Logical, Predicate};
        use LogicalExpression::{And, Not, Or};

        match self {
            Logical(l) => {
                match l.as_ref() {
                    And(l, r) | Or(l, r) => {
                        l.validate(schema)?;
                        r.validate(schema)?;
                    }
                    Not(r) => {
                        r.validate(schema)?;
                    }
                }

                Ok(())
            }
            Predicate(p) => {
                use BinaryOperator::{
                    Contains, Equals, Greater, GreaterOrEqual, In, Less, LessOrEqual, NotEquals,
                    NotIn, Postfix, Prefix, Regex,
                };

                let spans = &p.spans;

                // lhs and rhs must be the same type
                let Some(lhs_type) = p.lhs.my_type(schema) else {
                    return raise_err(MSG_UNKNOWN_LHS, spans.lhs);
                };

                if p.op != Regex // Regex RHS is always Regex, and LHS is always String
                    && p.op != In // In/NotIn supports IPAddr in IpCidr
                    && p.op != NotIn
                    && lhs_type != &p.rhs.my_type()
                {
                    return raise_err(MSG_TYPE_MISMATCH_LHS_RHS, spans.predicate);
                }

                let (lower, _any) = p.lhs.get_transformations();

                // LHS transformations only makes sense with string fields
                if lower && lhs_type != &Type::String {
                    return raise_err(MSG_LOWER_ONLY_FOR_STRING, spans.lhs);
                }

                match p.op {
                    Equals | NotEquals => Ok(()),
                    Regex => {
                        // unchecked path above
                        match lhs_type {
                            Type::String => Ok(()),
                            _ => raise_err(MSG_REGEX_ONLY_FOR_STRING, spans.lhs),
                        }
                    }
                    Prefix | Postfix => match p.rhs {
                        Value::String(_) => Ok(()),
                        _ => raise_err(MSG_PREFIX_POSTFIX_ONLY_FOR_STRING, spans.rhs),
                    },
                    Greater | GreaterOrEqual | Less | LessOrEqual => match p.rhs {
                        Value::Int(_) => Ok(()),
                        _ => raise_err(MSG_ONLY_FOR_INT, spans.rhs),
                    },
                    In | NotIn => {
                        // unchecked path above
                        match (lhs_type, &p.rhs) {
                            (Type::IpAddr, Value::IpCidr(_)) => Ok(()),
                            _ => raise_err(MSG_ONLY_FOR_CIDR, spans.rhs),
                        }
                    }
                    Contains => match p.rhs {
                        Value::String(_) => Ok(()),
                        _ => raise_err(MSG_CONTAINS_ONLY_FOR_CIDR, spans.rhs),
                    },
                } // match p.op
            } // Predicate(p)
        } // match self
    } // fn validate
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::parse;
    use std::sync::LazyLock;

    pub static SCHEMA: LazyLock<Schema> = LazyLock::new(|| {
        let mut s = Schema::default();
        s.add_field("string", Type::String);
        s.add_field("int", Type::Int);
        s.add_field("ipaddr", Type::IpAddr);
        s
    });

    #[test]
    fn unknown_field() {
        let expression = parse(r#"unkn == "abc""#).unwrap();
        assert_eq!(
            expression.validate(&SCHEMA).unwrap_err().message,
            "Unknown LHS field"
        );
    }

    fn err_span(input: &str) -> (Span, &str) {
        let err = parse(input).unwrap().validate(&SCHEMA).unwrap_err();
        (err.span, &input[err.span.start..err.span.end])
    }

    #[test]
    fn error_points_at_offending_operand() {
        let (span, text) = err_span(r#"string == "a" && unkn == "abc""#);
        assert_eq!(text, "unkn");
        assert_eq!((span.start, span.end), (17, 21));

        assert_eq!(err_span(r#"string == 123"#).1, "string == 123");
        assert_eq!(err_span(r#"lower(int) == 123"#).1, "lower(int)");
        assert_eq!(err_span(r#"int in 192.168.0.0/24"#).1, "192.168.0.0/24");
        assert_eq!(err_span(r#"ipaddr in 192.168.0.1"#).1, "192.168.0.1");
        assert_eq!(err_span(r#"(string > "a")"#).1, "\"a\"");
    }

    #[test]
    fn error_span_is_multiline_aware() {
        let input = "string == \"a\" &&\n  unkn == \"abc\"";
        let err = parse(input).unwrap().validate(&SCHEMA).unwrap_err();
        assert_eq!(
            err.to_pest_error(input).line_col,
            pest::error::LineColLocation::Span((2, 3), (2, 7))
        );
    }

    #[test]
    fn error_renders_as_pest_error() {
        let input = r#"string == "a" && unkn == "abc""#;
        let err = parse(input).unwrap().validate(&SCHEMA).unwrap_err();
        let pest_err = err.to_pest_error(input);

        assert_eq!(
            pest_err.line_col,
            pest::error::LineColLocation::Span((1, 18), (1, 22))
        );
        assert_eq!(
            pest_err.location,
            pest::error::InputLocation::Span((17, 21))
        );
        assert_eq!(err.to_string(), "Unknown LHS field");
        assert!(pest_err.to_string().ends_with("= Unknown LHS field"));
    }

    #[test]
    fn string_lhs() {
        let tests = vec![
            r#"string == "abc""#,
            r#"string != "abc""#,
            r#"string ~ "abc""#,
            r#"string ^= "abc""#,
            r#"string =^ "abc""#,
            r#"lower(string) =^ "abc""#,
        ];
        for input in tests {
            let expression = parse(input).unwrap();
            expression.validate(&SCHEMA).unwrap();
        }

        let failing_tests = vec![
            r#"string == 192.168.0.1"#,
            r#"string == 192.168.0.0/24"#,
            r#"string == 123"#,
            r#"string in "abc""#,
        ];
        for input in failing_tests {
            let expression = parse(input).unwrap();
            assert!(expression.validate(&SCHEMA).is_err());
        }
    }

    #[test]
    fn ipaddr_lhs() {
        let tests = vec![
            r#"ipaddr == 192.168.0.1"#,
            r#"ipaddr == fd00::1"#,
            r#"ipaddr in 192.168.0.0/24"#,
            r#"ipaddr in fd00::/64"#,
            r#"ipaddr not in 192.168.0.0/24"#,
            r#"ipaddr not in fd00::/64"#,
        ];
        for input in tests {
            let expression = parse(input).unwrap();
            expression.validate(&SCHEMA).unwrap();
        }

        let failing_tests = vec![
            r#"ipaddr == "abc""#,
            r#"ipaddr == 123"#,
            r#"ipaddr in 192.168.0.1"#,
            r#"ipaddr in fd00::1"#,
            r#"ipaddr == 192.168.0.0/24"#,
            r#"ipaddr == fd00::/64"#,
            r#"lower(ipaddr) == fd00::1"#,
        ];
        for input in failing_tests {
            let expression = parse(input).unwrap();
            assert!(expression.validate(&SCHEMA).is_err());
        }
    }

    #[test]
    fn int_lhs() {
        let tests = vec![
            r#"int == 123"#,
            r#"int >= 123"#,
            r#"int <= 123"#,
            r#"int > 123"#,
            r#"int < 123"#,
        ];
        for input in tests {
            let expression = parse(input).unwrap();
            expression.validate(&SCHEMA).unwrap();
        }

        let failing_tests = vec![
            r#"int == "abc""#,
            r#"int in 192.168.0.0/24"#,
            r#"lower(int) == 123"#,
        ];
        for input in failing_tests {
            let expression = parse(input).unwrap();
            assert!(expression.validate(&SCHEMA).is_err());
        }
    }
}
