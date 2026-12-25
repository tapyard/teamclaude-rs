//! JavaScript semantics the sample's behaviour rests on: number formatting and parsing, `JSON.stringify`,
//! `Date`, truthiness, URI escaping and UTF-16 string lengths, all of it pure; how a call of an async function runs
//! (`promise`), and `WeakMap`.

pub mod date;
pub mod json;
pub mod json_error;
pub mod number;
pub mod promise;
pub mod string;
pub mod value;
pub mod weak_map;

#[cfg(test)]
mod tests;

pub use json::{parse, parse_bytes, stringify, stringify_indent};
pub use number::{is_integer, is_safe_integer, parse_float, parse_int, parse_number, round, to_fixed, to_string};
pub use string::{decode_uri_component, encode_uri_component, trim, utf16_len, utf16_slice};
pub use value::{is_object, number_of, string_of, truthy, truthy_opt};
