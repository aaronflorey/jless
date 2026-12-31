//! Runs jq filters over a document, using the jaq interpreter.

use std::fmt::Write;
use std::ops::ControlFlow;

use jaq_core::data::{DataT, HasLut};
use jaq_core::load::{self, Arena, File, Loader};
use jaq_core::{compile, native, Compiler, Ctx, Filter, Lut, Vars};
use jaq_json::{read, Map, Num, Val};
use jaq_std::input::{HasInputs, Inputs, RcIter};
use yaml_rust::{Yaml, YamlLoader};

use crate::options::DataFormat;

// What filters can access besides their input. `inputs` lets a filter read the
// remaining top-level values.
struct Runtime;

#[derive(Clone)]
struct RuntimeData<'a> {
    lut: &'a Lut<Runtime>,
    inputs: Inputs<'a, Val>,
}

impl DataT for Runtime {
    type V<'a> = Val;
    type Data<'a> = RuntimeData<'a>;
}

impl<'a> HasLut<'a, Runtime> for RuntimeData<'a> {
    fn lut(&self) -> &'a Lut<Runtime> {
        self.lut
    }
}

impl<'a> HasInputs<'a, Val> for RuntimeData<'a> {
    fn inputs(&self) -> Inputs<'a, Val> {
        self.inputs
    }
}

/// Runs `filter` on each top-level value of `text`, like `jq` does, and passes
/// every result to `on_result` as single-line JSON until it breaks.
///
/// Stops at the first error, which may come after some results were passed on.
pub fn run(
    filter: &str,
    text: &str,
    format: DataFormat,
    mut on_result: impl FnMut(String) -> ControlFlow<()>,
) -> Result<(), String> {
    let filter = compile_filter(filter)?;
    let values: Box<dyn Iterator<Item = Result<Val, String>>> = match format {
        DataFormat::Json => {
            Box::new(read::parse_many(text.as_bytes()).map(|v| v.map_err(|err| err.to_string())))
        }
        DataFormat::Yaml => {
            let docs = YamlLoader::load_from_str(text).map_err(|err| err.to_string())?;
            Box::new(docs.into_iter().map(|doc| Ok(yaml_to_val(doc))))
        }
    };
    let inputs = RcIter::new(values);
    let data = RuntimeData {
        lut: &filter.lut,
        inputs: &inputs,
    };

    for input in &inputs {
        let ctx = Ctx::<Runtime>::new(data.clone(), Vars::new([]));
        for result in filter.id.run((ctx, input?)) {
            let value = match result {
                Ok(value) => value,
                Err(exception) => {
                    return match exception.get_err() {
                        Ok(err) => Err(err.to_string()),
                        // The filter called `halt`.
                        Err(_) => Ok(()),
                    };
                }
            };
            let mut json = String::new();
            write_json(&mut json, &value);
            if on_result(json).is_break() {
                return Ok(());
            }
        }
    }
    Ok(())
}

fn compile_filter(code: &str) -> Result<Filter<Runtime>, String> {
    let defs = jaq_core::defs()
        .chain(jaq_std::defs())
        .chain(jaq_json::defs());
    let funs = jaq_core::funs()
        .chain(jaq_std::funs())
        .chain(jaq_json::funs())
        .chain(
            jaq_std::input::funs()
                .into_vec()
                .into_iter()
                .map(native::run),
        )
        // Filters only get to see the document, not the process environment.
        .filter(|(name, ..)| *name != "env");

    let arena = Arena::default();
    let modules = Loader::new(defs)
        .load(&arena, File { code, path: () })
        .map_err(|errors| describe_errors(errors, |err| describe_load_error(code, err)))?;
    Compiler::default()
        .with_funs(funs)
        .compile(modules)
        .map_err(|errors| describe_errors(errors, |err| describe_undefined(code, err)))
}

fn describe_errors<S, P, E>(
    errors: load::Errors<S, P, E>,
    describe: impl Fn(E) -> Vec<String>,
) -> String {
    let messages: Vec<String> = errors
        .into_iter()
        .flat_map(|(_file, err)| describe(err))
        .collect();
    format!("Invalid filter: {}", messages.join("; "))
}

fn describe_load_error(code: &str, error: load::Error<&str>) -> Vec<String> {
    let expected = |what: &str, found: &str| {
        if found.is_empty() {
            format!("expected {what} at the end")
        } else {
            format!("expected {what} at column {}", column(code, found))
        }
    };
    match error {
        load::Error::Io(errors) => errors.into_iter().map(|(_path, err)| err).collect(),
        load::Error::Lex(errors) => errors
            .into_iter()
            .map(|(expect, found)| expected(expect.as_str(), found))
            .collect(),
        load::Error::Parse(errors) => errors
            .into_iter()
            .map(|(expect, found)| expected(expect.as_str(), found))
            .collect(),
    }
}

fn describe_undefined(code: &str, errors: Vec<compile::Error<&str>>) -> Vec<String> {
    errors
        .into_iter()
        .map(|(name, kind)| {
            let arity = match kind {
                compile::Undefined::Filter(arity) => format!("/{arity}"),
                _ => String::new(),
            };
            format!(
                "undefined {} {name}{arity} at column {}",
                kind.as_str(),
                column(code, name)
            )
        })
        .collect()
}

// `part` must be a slice of `code`.
fn column(code: &str, part: &str) -> usize {
    code[..load::span(code, part).start].chars().count() + 1
}

fn yaml_to_val(yaml: Yaml) -> Val {
    match yaml {
        Yaml::Integer(i) => Val::Num(Num::from_integral(i)),
        Yaml::Real(ref text) => match read::parse_single_num(text.as_bytes()) {
            Some(num) => Val::Num(num),
            // YAML-only spellings, such as `.5` and `.inf`.
            None => yaml
                .as_f64()
                .map_or_else(|| Val::from(text.clone()), Val::from),
        },
        Yaml::String(s) => Val::from(s),
        Yaml::Boolean(b) => Val::from(b),
        Yaml::Array(items) => items.into_iter().map(yaml_to_val).collect(),
        Yaml::Hash(entries) => Val::obj(
            entries
                .into_iter()
                .map(|(key, value)| (yaml_to_val(key), yaml_to_val(value)))
                .collect::<Map>(),
        ),
        Yaml::Null | Yaml::Alias(_) | Yaml::BadValue => Val::Null,
    }
}

// jaq values are a superset of JSON, so its own formatter can produce text that
// is not JSON.
fn write_json(out: &mut String, value: &Val) {
    match value {
        Val::Arr(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_json(out, item);
            }
            out.push(']');
        }
        Val::Obj(entries) => {
            out.push('{');
            for (i, (key, value)) in entries.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                match key {
                    Val::TStr(_) | Val::BStr(_) => write_json(out, key),
                    _ => {
                        let mut text = String::new();
                        write_json(&mut text, key);
                        write_json(out, &Val::from(text));
                    }
                }
                out.push(':');
                write_json(out, value);
            }
            out.push('}');
        }
        Val::BStr(bytes) => write_json(out, &Val::TStr(bytes.clone())),
        // jq's representation of numbers JSON does not have.
        Val::Num(Num::Float(n)) if n.is_nan() => out.push_str("null"),
        Val::Num(Num::Float(n)) if n.is_infinite() => {
            write_json(out, &Val::from(f64::MAX.copysign(*n)))
        }
        Val::Num(Num::Dec(text)) => out.push_str(text.trim_start_matches('+')),
        Val::Null | Val::Bool(_) | Val::Num(_) | Val::TStr(_) => {
            write!(out, "{value}").expect("writing to a String cannot fail")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::flatjson;

    fn run_all(filter: &str, text: &str, format: DataFormat) -> (Vec<String>, Result<(), String>) {
        let mut results = Vec::new();
        let outcome = run(filter, text, format, |json| {
            results.push(json);
            ControlFlow::Continue(())
        });
        (results, outcome)
    }

    fn json(filter: &str, text: &str) -> Vec<String> {
        let (results, outcome) = run_all(filter, text, DataFormat::Json);
        outcome.unwrap();
        results
    }

    #[test]
    fn preserves_key_order_and_number_precision() {
        assert_eq!(
            json(
                ".",
                r#"{"z": 12345678901234567890123, "a": 1.10000000000000000000001, "m": 1e1000}"#
            ),
            [r#"{"z":12345678901234567890123,"a":1.10000000000000000000001,"m":1e1000}"#]
        );
    }

    #[test]
    fn runs_once_per_document_and_exposes_the_rest_as_inputs() {
        let docs = "{\"n\": 1}\n{\"n\": 2}\n{\"n\": 3}";
        assert_eq!(json(".n", docs), ["1", "2", "3"]);
        assert_eq!(json("[., inputs] | map(.n) | add", docs), ["6"]);
    }

    #[test]
    fn results_are_always_parseable_json() {
        let results = json(
            r#"nan, infinite, -infinite, ("+1.5" | tonumber), ("a\"\u0001é" | ., tobytes), {(1, true | tojson): 2}, [], {}"#,
            "null",
        );
        for result in &results {
            serde_json::from_str::<serde_json::Value>(result)
                .unwrap_or_else(|err| panic!("{result}: {err}"));
            flatjson::parse_top_level_json(result.clone())
                .unwrap_or_else(|err| panic!("{result}: {err}"));
        }
        assert_eq!(results[0], "null");
        assert_eq!(results[3], "1.5");
    }

    #[test]
    fn yaml_strings_and_keys_keep_their_values() {
        let text = "path: 'C:\\new \"dir\"'\ntext: \"a\\nb\"\n1: one\nhalf: .5\n";
        let (results, outcome) = run_all(
            r#".path, (.text | length), .[1], .half, (keys | length), ."#,
            text,
            DataFormat::Yaml,
        );
        outcome.unwrap();
        assert_eq!(
            results,
            [
                r#""C:\\new \"dir\"""#,
                "3",
                r#""one""#,
                "0.5",
                "4",
                r#"{"path":"C:\\new \"dir\"","text":"a\nb","1":"one","half":0.5}"#,
            ]
        );
    }

    #[test]
    fn errors_say_what_is_wrong_and_keep_earlier_results() {
        for (filter, expected) in [
            (".a | nope(1)", "undefined filter nope/1 at column 6"),
            (".a | $x", "undefined variable $x at column 6"),
            (".a | (", "at the end"),
            (".a ]", "at column 4"),
            ("env", "undefined filter env/0"),
        ] {
            let (_, outcome) = run_all(filter, "{}", DataFormat::Json);
            let err = outcome.unwrap_err();
            assert!(err.contains(expected), "{filter}: {err}");
        }

        let (results, outcome) = run_all(".[] | .a", r#"[{"a": 1}, 2]"#, DataFormat::Json);
        assert_eq!(results, ["1"]);
        assert!(outcome.is_err());
    }

    #[test]
    fn halt_ends_the_results() {
        assert_eq!(json("., halt, .", "1 2"), ["1"]);
    }

    #[test]
    fn unbounded_results_stop_when_the_caller_breaks() {
        let mut count = 0;
        run("repeat(1)", "null", DataFormat::Json, |_| {
            count += 1;
            if count == 3 {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        })
        .unwrap();
        assert_eq!(count, 3);
    }
}
