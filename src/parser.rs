extern crate pest;

use crate::ast::{
    BinaryOperator, Expression, Lhs, LhsTransformations, LogicalExpression, Predicate, Value,
};
use cidr::{IpCidr, Ipv4Cidr, Ipv6Cidr};
use pest::error::Error as ParseError;
use pest::error::ErrorVariant;
use pest::iterators::Pair;
use pest::pratt_parser::Assoc as AssocNew;
use pest::pratt_parser::{Op, PrattParser};
use pest::Parser;
use regex::Regex;
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::Arc;

/// Compiled regexes shared by identical pattern strings, so that a pattern used by
/// N predicates is compiled once and keeps a single search cache.
#[derive(Default, Debug)]
pub struct RegexCache {
    map: HashMap<String, Arc<Regex>>,
    /// Patterns inserted by the parse in progress, so that a failed parse can roll
    /// them back without scanning the whole cache.
    inserted: Vec<String>,
}

impl RegexCache {
    /// Drops every cached regex that is no longer referenced by any expression.
    pub fn prune(&mut self) {
        self.map.retain(|_, r| Arc::strong_count(r) > 1);
    }

    /// Drops the given patterns if the cache holds the only remaining reference.
    pub fn release(&mut self, patterns: impl IntoIterator<Item = String>) {
        for p in patterns {
            if self.map.get(&p).is_some_and(|r| Arc::strong_count(r) == 1) {
                self.map.remove(&p);
            }
        }
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.map.len()
    }
}

type ParseResult<T> = Result<T, ParseError<Rule>>;

/// cbindgen:ignore
// Bug: https://github.com/eqrion/cbindgen/issues/286
trait IntoParseResult<T> {
    #[allow(clippy::result_large_err)] // it's fine as parsing is not the hot path
    fn into_parse_result(self, pair: &Pair<Rule>) -> ParseResult<T>;
}

impl<T, E> IntoParseResult<T> for Result<T, E>
where
    E: ToString,
{
    fn into_parse_result(self, pair: &Pair<Rule>) -> ParseResult<T> {
        self.map_err(|e| {
            let span = pair.as_span();

            let err_var = ErrorVariant::CustomError {
                message: e.to_string(),
            };

            ParseError::new_from_span(err_var, span)
        })
    }
}

#[derive(Parser)]
#[grammar = "atc_grammar.pest"]
struct ATCParser {
    pratt_parser: PrattParser<Rule>,
}

macro_rules! parse_num {
    ($node:expr, $ty:ident, $radix:expr) => {
        $ty::from_str_radix($node.as_str(), $radix).into_parse_result(&$node)
    };
}

impl ATCParser {
    fn new() -> Self {
        Self {
            pratt_parser: PrattParser::new()
                .op(Op::infix(Rule::and_op, AssocNew::Left))
                .op(Op::infix(Rule::or_op, AssocNew::Left)),
        }
    }
    // matcher = { SOI ~ expression ~ EOI }
    #[allow(clippy::result_large_err)] // it's fine as parsing is not the hot path
    fn parse_matcher(&mut self, source: &str, cache: &mut RegexCache) -> ParseResult<Expression> {
        let pairs = ATCParser::parse(Rule::matcher, source)?;
        let expr_pair = pairs.peek().unwrap().into_inner().peek().unwrap();
        let rule = expr_pair.as_rule();
        match rule {
            Rule::expression => parse_expression(expr_pair, &self.pratt_parser, cache),
            _ => unreachable!(),
        }
    }
}

#[allow(clippy::result_large_err)] // it's fine as parsing is not the hot path
fn parse_ident(pair: Pair<Rule>) -> ParseResult<String> {
    Ok(pair.as_str().into())
}

#[allow(clippy::result_large_err)] // it's fine as parsing is not the hot path
fn parse_lhs(pair: Pair<Rule>) -> ParseResult<Lhs> {
    let pairs = pair.into_inner();
    let pair = pairs.peek().unwrap();
    let rule = pair.as_rule();
    Ok(match rule {
        Rule::transform_func => parse_transform_func(pair)?,
        Rule::ident => {
            let var = parse_ident(pair)?;
            Lhs {
                var_name: var,
                transformations: Vec::new(),
            }
        }
        _ => unreachable!(),
    })
}

// rhs = { str_literal | ip_literal | int_literal }
#[allow(clippy::result_large_err)] // it's fine as parsing is not the hot path
fn parse_rhs(pair: Pair<Rule>) -> ParseResult<Value> {
    let pairs = pair.into_inner();
    let pair = pairs.peek().unwrap();
    let rule = pair.as_rule();
    Ok(match rule {
        Rule::str_literal => Value::String(parse_str_literal(pair)?),
        Rule::rawstr_literal => Value::String(parse_rawstr_literal(pair)?),
        Rule::ipv4_cidr_literal => Value::IpCidr(IpCidr::V4(parse_ipv4_cidr_literal(pair)?)),
        Rule::ipv6_cidr_literal => Value::IpCidr(IpCidr::V6(parse_ipv6_cidr_literal(pair)?)),
        Rule::ipv4_literal => Value::IpAddr(IpAddr::V4(parse_ipv4_literal(pair)?)),
        Rule::ipv6_literal => Value::IpAddr(IpAddr::V6(parse_ipv6_literal(pair)?)),
        Rule::int_literal => Value::Int(parse_int_literal(pair)?),
        _ => unreachable!(),
    })
}

// str_literal = ${ "\"" ~ str_inner ~ "\"" }
#[allow(clippy::result_large_err)] // it's fine as parsing is not the hot path
fn parse_str_literal(pair: Pair<Rule>) -> ParseResult<String> {
    let char_pairs = pair.into_inner();
    let mut s = String::new();
    for char_pair in char_pairs {
        let rule = char_pair.as_rule();
        match rule {
            Rule::str_esc => s.push(parse_str_esc(char_pair)),
            Rule::str_char => s.push(parse_str_char(char_pair)),
            _ => unreachable!(),
        }
    }
    Ok(s)
}

// rawstr_literal = ${ "r#\"" ~ rawstr_char* ~ "\"#" }
// rawstr_char = { !"\"#" ~ ANY }
#[allow(clippy::result_large_err)] // it's fine as parsing is not the hot path
fn parse_rawstr_literal(pair: Pair<Rule>) -> ParseResult<String> {
    let char_pairs = pair.into_inner();
    let mut s = String::new();
    for char_pair in char_pairs {
        let rule = char_pair.as_rule();
        match rule {
            Rule::rawstr_char => s.push(parse_str_char(char_pair)),
            _ => unreachable!(),
        }
    }
    Ok(s)
}

fn parse_str_esc(pair: Pair<Rule>) -> char {
    match pair.as_str() {
        r#"\""# => '"',
        r#"\\"# => '\\',
        r#"\n"# => '\n',
        r#"\r"# => '\r',
        r#"\t"# => '\t',

        _ => unreachable!(),
    }
}
fn parse_str_char(pair: Pair<Rule>) -> char {
    pair.as_str().chars().next().unwrap()
}

#[allow(clippy::result_large_err)] // it's fine as parsing is not the hot path
fn parse_ipv4_cidr_literal(pair: Pair<Rule>) -> ParseResult<Ipv4Cidr> {
    pair.as_str().parse().into_parse_result(&pair)
}

#[allow(clippy::result_large_err)] // it's fine as parsing is not the hot path
fn parse_ipv6_cidr_literal(pair: Pair<Rule>) -> ParseResult<Ipv6Cidr> {
    pair.as_str().parse().into_parse_result(&pair)
}

#[allow(clippy::result_large_err)] // it's fine as parsing is not the hot path
fn parse_ipv4_literal(pair: Pair<Rule>) -> ParseResult<Ipv4Addr> {
    pair.as_str().parse().into_parse_result(&pair)
}

#[allow(clippy::result_large_err)] // it's fine as parsing is not the hot path
fn parse_ipv6_literal(pair: Pair<Rule>) -> ParseResult<Ipv6Addr> {
    pair.as_str().parse().into_parse_result(&pair)
}

#[allow(clippy::result_large_err)] // it's fine as parsing is not the hot path
fn parse_int_literal(pair: Pair<Rule>) -> ParseResult<i64> {
    let is_neg = pair.as_str().starts_with('-');
    let pairs = pair.into_inner();
    let pair = pairs.peek().unwrap(); // digits
    let rule = pair.as_rule();
    let radix = match rule {
        Rule::hex_digits => 16,
        Rule::oct_digits => 8,
        Rule::dec_digits => 10,
        _ => unreachable!(),
    };

    let mut num = parse_num!(pair, i64, radix)?;

    if is_neg {
        num = -num;
    }

    Ok(num)
}

// predicate = { lhs ~ binary_operator ~ rhs }
#[allow(clippy::result_large_err)] // it's fine as parsing is not the hot path
fn parse_predicate(pair: Pair<Rule>, cache: &mut RegexCache) -> ParseResult<Predicate> {
    let mut pairs = pair.into_inner();
    let lhs = parse_lhs(pairs.next().unwrap())?;
    let op = parse_binary_operator(pairs.next().unwrap());
    let rhs_pair = pairs.next().unwrap();
    let rhs = parse_rhs(rhs_pair.clone())?;
    Ok(Predicate {
        lhs,
        rhs: if op == BinaryOperator::Regex {
            let Value::String(s) = rhs else {
                return Err(ParseError::new_from_span(
                    ErrorVariant::CustomError {
                        message: "regex operator can only be used with String operands".to_string(),
                    },
                    rhs_pair.as_span(),
                ));
            };

            let cached = cache.map.get(&s).cloned();
            let r = match cached {
                Some(r) => r,
                None => {
                    let r = Arc::new(Regex::new(&s).map_err(|e| {
                        ParseError::new_from_span(
                            ErrorVariant::CustomError {
                                message: e.to_string(),
                            },
                            rhs_pair.as_span(),
                        )
                    })?);
                    cache.inserted.push(s.clone());
                    cache.map.insert(s, r.clone());
                    r
                }
            };

            Value::Regex(r)
        } else {
            rhs
        },
        op,
    })
}

// transform_func = { ident ~ "(" ~ lhs ~ ")" }
#[allow(clippy::result_large_err)] // it's fine as parsing is not the hot path
fn parse_transform_func(pair: Pair<Rule>) -> ParseResult<Lhs> {
    let span = pair.as_span();
    let pairs = pair.into_inner();
    let mut pairs = pairs.peekable();
    let func_name = pairs.next().unwrap().as_str().to_string();
    let mut lhs = parse_lhs(pairs.next().unwrap())?;
    lhs.transformations.push(match func_name.as_str() {
        "lower" => LhsTransformations::Lower,
        "any" => LhsTransformations::Any,
        unknown => {
            return Err(ParseError::new_from_span(
                ErrorVariant::CustomError {
                    message: format!("unknown transformation function: {unknown}"),
                },
                span,
            ));
        }
    });

    Ok(lhs)
}

// binary_operator = { "==" | "!=" | "~" | "^=" | "=^" | ">=" |
//                     ">" | "<=" | "<" | "in" | "not" ~ "in" | "contains" }
fn parse_binary_operator(pair: Pair<Rule>) -> BinaryOperator {
    let rule = pair.as_str();
    use BinaryOperator as BinaryOp;
    match rule {
        "==" => BinaryOp::Equals,
        "!=" => BinaryOp::NotEquals,
        "~" => BinaryOp::Regex,
        "^=" => BinaryOp::Prefix,
        "=^" => BinaryOp::Postfix,
        ">=" => BinaryOp::GreaterOrEqual,
        ">" => BinaryOp::Greater,
        "<=" => BinaryOp::LessOrEqual,
        "<" => BinaryOp::Less,
        "in" => BinaryOp::In,
        "not in" => BinaryOp::NotIn,
        "contains" => BinaryOp::Contains,
        _ => unreachable!(),
    }
}

// parenthesised_expression = { not_op? ~ "(" ~ expression ~ ")" }
#[allow(clippy::result_large_err)] // it's fine as parsing is not the hot path
fn parse_parenthesised_expression(
    pair: Pair<Rule>,
    pratt: &PrattParser<Rule>,
    cache: &mut RegexCache,
) -> ParseResult<Expression> {
    let mut pairs = pair.into_inner();
    let pair = pairs.next().unwrap();
    let rule = pair.as_rule();
    match rule {
        Rule::expression => parse_expression(pair, pratt, cache),
        Rule::not_op => Ok(Expression::Logical(Box::new(LogicalExpression::Not(
            parse_expression(pairs.next().unwrap(), pratt, cache)?,
        )))),
        _ => unreachable!(),
    }
}

// term = { predicate | parenthesised_expression }
#[allow(clippy::result_large_err)] // it's fine as parsing is not the hot path
fn parse_term(
    pair: Pair<Rule>,
    pratt: &PrattParser<Rule>,
    cache: &mut RegexCache,
) -> ParseResult<Expression> {
    let pairs = pair.into_inner();
    let inner_rule = pairs.peek().unwrap();
    let rule = inner_rule.as_rule();
    match rule {
        Rule::predicate => Ok(Expression::Predicate(parse_predicate(inner_rule, cache)?)),
        Rule::parenthesised_expression => parse_parenthesised_expression(inner_rule, pratt, cache),
        _ => unreachable!(),
    }
}

// expression = { term ~ ( logical_operator ~ term )* }
#[allow(clippy::result_large_err)] // it's fine as parsing is not the hot path
fn parse_expression(
    pair: Pair<Rule>,
    pratt: &PrattParser<Rule>,
    cache: &mut RegexCache,
) -> ParseResult<Expression> {
    let pairs = pair.into_inner();
    pratt
        .map_primary(|operand| match operand.as_rule() {
            Rule::term => parse_term(operand, pratt, cache),
            _ => unreachable!(),
        })
        .map_infix(|lhs, op, rhs| {
            Ok(match op.as_rule() {
                Rule::and_op => Expression::Logical(Box::new(LogicalExpression::And(lhs?, rhs?))),
                Rule::or_op => Expression::Logical(Box::new(LogicalExpression::Or(lhs?, rhs?))),
                _ => unreachable!(),
            })
        })
        .parse(pairs)
}

#[allow(clippy::result_large_err)] // it's fine as parsing is not the hot path
pub fn parse(source: &str) -> ParseResult<Expression> {
    parse_with_cache(source, &mut RegexCache::default())
}

/// Parses `source`, sharing compiled regexes through `cache`.
///
/// If parsing fails, the regexes compiled by this call are removed from `cache` again,
/// so failed inputs never leave entries behind that nothing else references.
#[allow(clippy::result_large_err)] // it's fine as parsing is not the hot path
pub fn parse_with_cache(source: &str, cache: &mut RegexCache) -> ParseResult<Expression> {
    cache.inserted.clear();
    let result = ATCParser::new().parse_matcher(source, cache);
    let inserted = std::mem::take(&mut cache.inserted);
    if result.is_err() {
        // The partially built expression is dropped, so only the cache owns these.
        for pattern in inserted {
            cache.map.remove(&pattern);
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_bad_syntax() {
        assert_eq!(
            parse("! a == 1").unwrap_err().to_string(),
            " --> 1:1\n  |\n1 | ! a == 1\n  | ^---\n  |\n  = expected term"
        );
        assert_eq!(
            parse("a == 1 || ! b == 2").unwrap_err().to_string(),
            " --> 1:11\n  |\n1 | a == 1 || ! b == 2\n  |           ^---\n  |\n  = expected term"
        );
        assert_eq!(
            parse("(a == 1 || b == 2) && ! c == 3")
                .unwrap_err()
                .to_string(),
                " --> 1:23\n  |\n1 | (a == 1 || b == 2) && ! c == 3\n  |                       ^---\n  |\n  = expected term"
        );
    }

    #[test]
    fn failed_parse_does_not_leave_regexes_in_cache() {
        let mut cache = RegexCache::default();
        for i in 0..100 {
            // the first regex compiles, the second one fails
            let src = format!("path ~ \"^/ok{i}\" && path ~ \"(\"");
            assert!(parse_with_cache(&src, &mut cache).is_err());
            assert_eq!(cache.len(), 0);
        }
        // syntax errors after a valid regex are rolled back as well
        assert!(parse_with_cache("path ~ \"^/ok\" && ! a == 1", &mut cache).is_err());
        assert_eq!(cache.len(), 0);
    }

    #[test]
    fn failed_parse_keeps_regexes_owned_by_other_expressions() {
        let mut cache = RegexCache::default();
        let kept = parse_with_cache("path ~ \"^/shared\"", &mut cache).unwrap();
        assert_eq!(cache.len(), 1);

        // reuses `^/shared` (not newly inserted), adds `^/new`, then fails
        let src = "path ~ \"^/shared\" && path ~ \"^/new\" && path ~ \"(\"";
        assert!(parse_with_cache(src, &mut cache).is_err());
        assert_eq!(cache.len(), 1);

        // the surviving entry is still shared with the earlier expression
        let again = parse_with_cache("path ~ \"^/shared\"", &mut cache).unwrap();
        let (Expression::Predicate(a), Expression::Predicate(b)) = (&kept, &again) else {
            unreachable!()
        };
        let (Value::Regex(a), Value::Regex(b)) = (&a.rhs, &b.rhs) else {
            unreachable!()
        };
        assert!(Arc::ptr_eq(a, b));
    }

    #[test]
    fn successful_parse_keeps_regexes_in_cache() {
        let mut cache = RegexCache::default();
        let _expr = parse_with_cache("path ~ \"^/a\" || path ~ \"^/b\"", &mut cache).unwrap();
        assert_eq!(cache.len(), 2);
    }
}
