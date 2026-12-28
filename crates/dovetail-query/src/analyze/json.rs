//! `JSON_OBJECT`, `JSON_VALUE` and the like.

use dovetail_common::{Result, SqlType, Value};
use dovetail_sql::{Expr as Ast, JsonChoice, JsonExpr, JsonKind, JsonWrapper};

use super::expr::Ctx;
use super::{error, Analyzer, Typed};
use crate::cast::{cast_kind, CastKind};
use crate::plan::*;

fn constant(value: Value, ty: SqlType) -> Typed {
    Typed::new(Expr::Const(value), ty)
}

fn text(s: &str) -> Typed {
    constant(Value::Text(s.into()), SqlType::Text)
}

impl Analyzer<'_> {
    pub(super) fn json(&self, json: &JsonExpr, ctx: &mut Ctx) -> Result<Typed> {
        let returning = json.returning.as_ref().map(|ty| self.db.known_type(ty)).transpose()?;
        match &json.kind {
            JsonKind::Object { strict, unique } => {
                let flags = vec![constant(Value::Bool(*strict), SqlType::Bool), constant(Value::Bool(*unique), SqlType::Bool)];
                self.json_built("object", flags, &json.args, returning, ctx)
            }
            JsonKind::Array { strict } => {
                self.json_built("array", vec![constant(Value::Bool(*strict), SqlType::Bool)], &json.args, returning, ctx)
            }
            JsonKind::Aggregate(_) => {
                let Some(Ast::Function(call)) = json.args.first() else { return error("XX000", "no aggregate") };
                let binary = match &returning {
                    Some(ty) => *ty == SqlType::Jsonb,
                    // Only for the type of the value.
                    None => match call.args.last() {
                        Some(value) => {
                            let mut other = Ctx { frame: ctx.frame, ctes: ctx.ctes, place: ctx.place, windows: ctx.windows, found: Default::default() };
                            self.json_argument(value, &mut other)?.ty == SqlType::Jsonb
                        }
                        None => false,
                    },
                };
                let mut call = (**call).clone();
                if binary {
                    call.name = call.name.replacen("json", "jsonb", 1);
                }
                let value = self.expr(&Ast::Function(Box::new(call)), ctx)?;
                self.json_returned(value, returning)
            }
            JsonKind::Scalar => {
                let value = self.json_argument(&json.args[0], ctx)?;
                match value.expr {
                    Expr::Const(Value::Null) => Ok(constant(Value::Null, SqlType::Json)),
                    _ => self.call("to_json", vec![value]),
                }
            }
            JsonKind::Serialize => {
                let ty = returning.unwrap_or(SqlType::Text);
                if !ty.is_string() && ty != SqlType::Bytea {
                    return error("42804", format!("cannot use type {ty} in RETURNING clause of JSON_SERIALIZE()"));
                }
                let value = self.expr(&json.args[0], ctx)?;
                let value = self.json_parsed(value, false)?;
                self.json_returned(value, Some(ty))
            }
            JsonKind::Parse { unique } => {
                let value = self.expr(&json.args[0], ctx)?;
                self.json_parsed(value, *unique)
            }
            JsonKind::Document => {
                let value = self.expr(&json.args[0], ctx)?;
                self.json_document(value)
            }
            JsonKind::Exists { names, on_error } => {
                let ty = returning.unwrap_or(SqlType::Bool);
                self.json_search(SearchKind::Exists, names, &JsonChoice::Null, on_error, ty, &json.args, ctx)
            }
            JsonKind::Value { names, on_empty, on_error } => {
                self.json_search(SearchKind::Value, names, on_empty, on_error, returning.unwrap_or(SqlType::Text), &json.args, ctx)
            }
            JsonKind::Query { names, wrapper, omit_quotes, on_empty, on_error } => {
                let kind = SearchKind::Query {
                    wraps_many: *wrapper != JsonWrapper::Without,
                    wraps_one: *wrapper == JsonWrapper::Always,
                    omit_quotes: *omit_quotes,
                };
                self.json_search(kind, names, on_empty, on_error, returning.unwrap_or(SqlType::Jsonb), &json.args, ctx)
            }
        }
    }

    fn json_argument(&self, e: &Ast, ctx: &mut Ctx) -> Result<Typed> {
        match self.json_row(e, ctx)? {
            Some(row) => Ok(row),
            None => self.expr(e, ctx),
        }
    }

    fn json_built(&self, what: &str, mut args: Vec<Typed>, items: &[Ast], returning: Option<SqlType>, ctx: &mut Ctx) -> Result<Typed> {
        let flags = args.len();
        for e in items {
            args.push(self.json_argument(e, ctx)?);
        }
        let step = if what == "object" { 2 } else { 1 };
        let binary = match &returning {
            Some(ty) => *ty == SqlType::Jsonb,
            None => args[flags..].iter().skip(step - 1).step_by(step).any(|a| a.ty == SqlType::Jsonb),
        };
        let value = self.call(&format!("__{}_{what}", if binary { "jsonb" } else { "json" }), args)?;
        self.json_returned(value, returning)
    }

    /// The bytes of a text in UTF-8.
    pub(super) fn utf8(&self, value: Typed) -> Result<Typed> {
        self.call("convert_from", vec![value, text("UTF8")])
    }

    /// A text as `json`.
    fn json_parsed(&self, value: Typed, unique: bool) -> Result<Typed> {
        let value = match &value.ty {
            SqlType::Jsonb | SqlType::Json | SqlType::Unknown => value,
            SqlType::Bytea => self.utf8(value)?,
            ty if ty.is_string() => value,
            ty => return error("42846", format!("cannot cast type {ty} to json")),
        };
        if unique && value.ty != SqlType::Jsonb {
            let value = Typed::new(self.convert(value, &SqlType::Json, false)?, SqlType::Json);
            return self.call("__json_unique", vec![value]);
        }
        Ok(Typed::new(self.convert(value, &SqlType::Json, false)?, SqlType::Json))
    }

    fn json_document(&self, value: Typed) -> Result<Typed> {
        let value = match &value.ty {
            SqlType::Jsonb | SqlType::Json | SqlType::Unknown => value,
            SqlType::Bytea => self.utf8(value)?,
            ty if ty.is_string() => value,
            ty => return error("42846", format!("cannot cast type {ty} to jsonb")),
        };
        Ok(Typed::new(self.convert(value, &SqlType::Jsonb, false)?, SqlType::Jsonb))
    }

    /// `json` or `jsonb` as the type after `RETURNING`.
    fn json_returned(&self, value: Typed, returning: Option<SqlType>) -> Result<Typed> {
        let Some(ty) = returning.filter(|ty| *ty != value.ty) else { return Ok(value) };
        Ok(match &ty {
            SqlType::Json | SqlType::Jsonb => Typed::new(self.convert(value, &ty, false)?, ty),
            SqlType::Bytea => {
                let value = Typed::new(self.convert(value, &SqlType::Text, false)?, SqlType::Text);
                self.call("convert_to", vec![value, text("UTF8")])?
            }
            _ if ty.is_string() => {
                let value = Typed::new(self.convert(value, &SqlType::Text, false)?, SqlType::Text);
                Typed::new(self.convert(value, &ty, false)?, ty)
            }
            _ => return error("42846", format!("cannot cast type {} to {ty}", value.ty)),
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn json_search(
        &self, kind: SearchKind, names: &[String], on_empty: &JsonChoice, on_error: &JsonChoice, ty: SqlType, args: &[Ast], ctx: &mut Ctx,
    ) -> Result<Typed> {
        let document = self.expr(&args[0], ctx)?;
        let document = self.json_document(document)?.expr;
        let path = self.expr(&args[1], ctx)?;
        if path.ty != SqlType::Unknown && path.ty != SqlType::JsonPath && !path.ty.is_string() {
            return error("42804", format!("JSON path expression must be of type jsonpath, not of type {}", path.ty));
        }
        let path = self.convert(path, &SqlType::JsonPath, false)?;
        let variables = match names {
            [] => Expr::Const(Value::Null),
            [all] if all == JsonExpr::ALL_VARIABLES => self.expr(&args[2], ctx)?.expr,
            _ => {
                let mut fields = vec![constant(Value::Bool(false), SqlType::Bool); 2];
                for (name, value) in names.iter().zip(&args[2..]) {
                    fields.extend([text(name), self.json_argument(value, ctx)?]);
                }
                self.call("__jsonb_object", fields)?.expr
            }
        };
        let on_empty = self.json_choice(on_empty, "EMPTY", kind, &ty, ctx)?;
        let on_error = self.json_choice(on_error, "ERROR", kind, &ty, ctx)?;
        let search = Expr::JsonSearch(Box::new(JsonSearch { kind, args: [document, path, variables], ty: ty.clone(), on_empty, on_error }));
        let is_immutable = search.is_pure();
        Ok(Typed::new(self.fold(search, is_immutable), ty))
    }

    /// `None` stands for an error.
    fn json_choice(&self, choice: &JsonChoice, when: &str, kind: SearchKind, ty: &SqlType, ctx: &mut Ctx) -> Result<Option<Expr>> {
        let made = |json: &str| {
            let value = crate::func::json::made(json, ty, &self.env);
            value.map(|v| Some(Expr::Const(v))).or_else(|_| {
                error("42804", format!("could not coerce ON {when} expression to the RETURNING type"))
            })
        };
        match choice {
            JsonChoice::Null => Ok(Some(Expr::Const(Value::Null))),
            JsonChoice::Error => Ok(None),
            JsonChoice::Bool(b) => made(if *b { "true" } else { "false" }),
            JsonChoice::Array => made("[]"),
            JsonChoice::Object => made("{}"),
            JsonChoice::Default(e) => {
                let value = self.expr(e, ctx)?;
                let mut is_constant = true;
                value.expr.any(&mut |e, _| {
                    is_constant &= !matches!(
                        e,
                        Expr::Column(_) | Expr::Outer { .. } | Expr::Subquery(_) | Expr::AggregateRef(_) | Expr::WindowRef(_) | Expr::SetRef(_)
                    );
                    !is_constant
                });
                if !is_constant {
                    return error("42804", "can only specify a constant, non-aggregate function, or operator expression for DEFAULT");
                }
                debug_assert!(kind != SearchKind::Exists);
                if value.ty != SqlType::Unknown && cast_kind(&value.ty, ty).is_none_or(|kind| kind > CastKind::Explicit) {
                    return error("42846", format!("cannot cast behavior expression of type {} to {ty}", value.ty));
                }
                Ok(Some(self.convert(value, ty, false)?))
            }
        }
    }
}
