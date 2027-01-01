//! The limit on the depth of a parse tree, and the error for a statement that
//! nests too deeply for it.

use serde::ser::{self, Impossible, Serialize, Serializer};

use crate::pg_query;
use crate::ParseError;

/// The deepest nesting of Protobuf messages in the parse tree of a SQL
/// statement that libpg_query writes. `PG_QUERY_SQL_ENCODE_MAX_DEPTH` in
/// `pg_query/libpg_query/src/pg_query_internal.h` is the same limit, and the
/// two must stay equal.
const SQL_TREE_MAX_DEPTH: u32 = 4096;

/// The message of libpg_query for a parse tree deeper than
/// [SQL_TREE_MAX_DEPTH].
const TREE_TOO_DEEP: &str = "parse tree is nested too deeply to serialize to protobuf";

/// Decodes a tree that libpg_query wrote. The decoder recurses for each nested
/// message, and a level of an expression is several messages, so it runs with
/// the stack of the passes after it, also on a thread with a small stack.
pub(crate) fn decode<M: prost::Message + Default>(data: &[u8]) -> Result<M, prost::DecodeError> {
    turso_ast::stack::with_stack_for_passes(|| M::decode_with_options(data, decode_options()))
}

/// The options of each decode of a tree that libpg_query wrote. The decoder
/// recurses for each nested message. It stops with a depth error when less
/// stack than the reserve of [turso_ast::stack] is left, so that the passes
/// after it have stack too.
pub(crate) fn decode_options() -> prost::DecodeOptions {
    match turso_ast::stack::reserve() {
        // libpg_query writes no deeper tree, so the limit stops only a
        // decode with a wrong measure of the stack.
        Some(reserve) => prost::DecodeOptions::new()
            .recursion_limit(SQL_TREE_MAX_DEPTH)
            .stack_reserve(reserve),
        // Without a measure of the stack, keep Prost's default limit of 100
        // messages, which a small stack can decode.
        None => prost::DecodeOptions::new(),
    }
}

/// The error for `error` if it says that the statement nests too deeply.
pub(crate) fn depth_error(error: &pg_query::Error) -> Option<ParseError> {
    match error {
        // libpg_query checks the stack as PostgreSQL does, with the same message.
        pg_query::Error::Parse(message) | pg_query::Error::Split(message)
            if message == turso_ast::stack::LIMIT_EXCEEDED || message == TREE_TOO_DEEP =>
        {
            Some(stack_depth_limit())
        }
        pg_query::Error::Decode(error) if error.is_depth_limit() => Some(stack_depth_limit()),
        // Bison's "memory exhausted" is not a depth error: PostgreSQL gives it
        // the SQLSTATE of a syntax error.
        _ => None,
    }
}

/// Takes a level of a recursive pass over a parse tree. Fails with the depth
/// error when little stack is left.
pub(crate) fn enter_level() -> Result<turso_ast::stack::Guard, ParseError> {
    turso_ast::stack::Guard::enter().map_err(|_| stack_depth_limit())
}

/// `value`, a part of a parse tree, as JSON. Code that must read each field of a
/// node, such as the search for type names, reads this copy. The copy recurses
/// for each nested value, so it checks the stack at each value, and fails with
/// the depth error when little stack is left.
pub(crate) fn to_json<T: Serialize + ?Sized>(value: &T) -> Result<serde_json::Value, ParseError> {
    Checked(value)
        .serialize(serde_json::value::Serializer)
        .map_err(|error| {
            // The parse tree has only structs, lists, options and scalars, which
            // JSON holds. Thus the only error is the error of the stack check.
            let message = error.to_string();
            debug_assert_eq!(message, turso_ast::stack::LIMIT_EXCEEDED);
            if message == turso_ast::stack::LIMIT_EXCEEDED {
                stack_depth_limit()
            } else {
                ParseError::internal_error(format!("a parse tree that JSON cannot hold: {message}"))
            }
        })
}

/// PostgreSQL's error for a statement that needs more stack than it has.
pub(crate) fn stack_depth_limit() -> ParseError {
    ParseError::sqlstate(
        crate::errcodes::ERRCODE_STATEMENT_TOO_COMPLEX,
        turso_ast::stack::LIMIT_EXCEEDED,
    )
}

/// A value that checks the stack before it serializes, and gives its parts the
/// same check.
struct Checked<T>(T);

impl<T: Serialize + ?Sized> Serialize for Checked<&T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let _stack = turso_ast::stack::Guard::enter().map_err(ser::Error::custom)?;
        self.0.serialize(Checked(serializer))
    }
}

impl<S: Serializer> Serializer for Checked<S> {
    type Ok = S::Ok;
    type Error = S::Error;
    type SerializeSeq = Checked<S::SerializeSeq>;
    type SerializeTuple = Impossible<S::Ok, S::Error>;
    type SerializeTupleStruct = Impossible<S::Ok, S::Error>;
    type SerializeTupleVariant = Impossible<S::Ok, S::Error>;
    type SerializeMap = Checked<S::SerializeMap>;
    type SerializeStruct = Checked<S::SerializeStruct>;
    type SerializeStructVariant = Impossible<S::Ok, S::Error>;

    fn serialize_bool(self, value: bool) -> Result<S::Ok, S::Error> {
        self.0.serialize_bool(value)
    }

    fn serialize_i8(self, value: i8) -> Result<S::Ok, S::Error> {
        self.0.serialize_i8(value)
    }

    fn serialize_i16(self, value: i16) -> Result<S::Ok, S::Error> {
        self.0.serialize_i16(value)
    }

    fn serialize_i32(self, value: i32) -> Result<S::Ok, S::Error> {
        self.0.serialize_i32(value)
    }

    fn serialize_i64(self, value: i64) -> Result<S::Ok, S::Error> {
        self.0.serialize_i64(value)
    }

    fn serialize_i128(self, value: i128) -> Result<S::Ok, S::Error> {
        self.0.serialize_i128(value)
    }

    fn serialize_u8(self, value: u8) -> Result<S::Ok, S::Error> {
        self.0.serialize_u8(value)
    }

    fn serialize_u16(self, value: u16) -> Result<S::Ok, S::Error> {
        self.0.serialize_u16(value)
    }

    fn serialize_u32(self, value: u32) -> Result<S::Ok, S::Error> {
        self.0.serialize_u32(value)
    }

    fn serialize_u64(self, value: u64) -> Result<S::Ok, S::Error> {
        self.0.serialize_u64(value)
    }

    fn serialize_u128(self, value: u128) -> Result<S::Ok, S::Error> {
        self.0.serialize_u128(value)
    }

    fn serialize_f32(self, value: f32) -> Result<S::Ok, S::Error> {
        self.0.serialize_f32(value)
    }

    fn serialize_f64(self, value: f64) -> Result<S::Ok, S::Error> {
        self.0.serialize_f64(value)
    }

    fn serialize_char(self, value: char) -> Result<S::Ok, S::Error> {
        self.0.serialize_char(value)
    }

    fn serialize_str(self, value: &str) -> Result<S::Ok, S::Error> {
        self.0.serialize_str(value)
    }

    fn serialize_bytes(self, value: &[u8]) -> Result<S::Ok, S::Error> {
        self.0.serialize_bytes(value)
    }

    fn serialize_none(self) -> Result<S::Ok, S::Error> {
        self.0.serialize_none()
    }

    fn serialize_some<T: Serialize + ?Sized>(self, value: &T) -> Result<S::Ok, S::Error> {
        self.0.serialize_some(&Checked(value))
    }

    fn serialize_unit(self) -> Result<S::Ok, S::Error> {
        self.0.serialize_unit()
    }

    fn serialize_unit_struct(self, name: &'static str) -> Result<S::Ok, S::Error> {
        self.0.serialize_unit_struct(name)
    }

    fn serialize_unit_variant(
        self,
        name: &'static str,
        index: u32,
        variant: &'static str,
    ) -> Result<S::Ok, S::Error> {
        self.0.serialize_unit_variant(name, index, variant)
    }

    fn serialize_newtype_struct<T: Serialize + ?Sized>(
        self,
        name: &'static str,
        value: &T,
    ) -> Result<S::Ok, S::Error> {
        self.0.serialize_newtype_struct(name, &Checked(value))
    }

    fn serialize_newtype_variant<T: Serialize + ?Sized>(
        self,
        name: &'static str,
        index: u32,
        variant: &'static str,
        value: &T,
    ) -> Result<S::Ok, S::Error> {
        self.0
            .serialize_newtype_variant(name, index, variant, &Checked(value))
    }

    fn serialize_seq(self, len: Option<usize>) -> Result<Self::SerializeSeq, S::Error> {
        self.0.serialize_seq(len).map(Checked)
    }

    fn serialize_tuple(self, _len: usize) -> Result<Self::SerializeTuple, S::Error> {
        Err(ser::Error::custom("a parse tree has no tuples"))
    }

    fn serialize_tuple_struct(
        self,
        _name: &'static str,
        _len: usize,
    ) -> Result<Self::SerializeTupleStruct, S::Error> {
        Err(ser::Error::custom("a parse tree has no tuples"))
    }

    fn serialize_tuple_variant(
        self,
        _name: &'static str,
        _index: u32,
        _variant: &'static str,
        _len: usize,
    ) -> Result<Self::SerializeTupleVariant, S::Error> {
        Err(ser::Error::custom("a parse tree has no tuples"))
    }

    fn serialize_map(self, len: Option<usize>) -> Result<Self::SerializeMap, S::Error> {
        self.0.serialize_map(len).map(Checked)
    }

    fn serialize_struct(
        self,
        name: &'static str,
        len: usize,
    ) -> Result<Self::SerializeStruct, S::Error> {
        self.0.serialize_struct(name, len).map(Checked)
    }

    fn serialize_struct_variant(
        self,
        _name: &'static str,
        _index: u32,
        _variant: &'static str,
        _len: usize,
    ) -> Result<Self::SerializeStructVariant, S::Error> {
        Err(ser::Error::custom("a parse tree has no struct variants"))
    }
}

impl<S: ser::SerializeSeq> ser::SerializeSeq for Checked<S> {
    type Ok = S::Ok;
    type Error = S::Error;

    fn serialize_element<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), S::Error> {
        self.0.serialize_element(&Checked(value))
    }

    fn end(self) -> Result<S::Ok, S::Error> {
        self.0.end()
    }
}

impl<S: ser::SerializeMap> ser::SerializeMap for Checked<S> {
    type Ok = S::Ok;
    type Error = S::Error;

    fn serialize_key<T: Serialize + ?Sized>(&mut self, key: &T) -> Result<(), S::Error> {
        self.0.serialize_key(&Checked(key))
    }

    fn serialize_value<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), S::Error> {
        self.0.serialize_value(&Checked(value))
    }

    fn end(self) -> Result<S::Ok, S::Error> {
        self.0.end()
    }
}

impl<S: ser::SerializeStruct> ser::SerializeStruct for Checked<S> {
    type Ok = S::Ok;
    type Error = S::Error;

    fn serialize_field<T: Serialize + ?Sized>(
        &mut self,
        key: &'static str,
        value: &T,
    ) -> Result<(), S::Error> {
        self.0.serialize_field(key, &Checked(value))
    }

    fn end(self) -> Result<S::Ok, S::Error> {
        self.0.end()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A chain of `arms` SELECTs joined with UNION ALL. pg_query nests the
    /// chain to the left: the tree has `arms + 7` messages on its deepest
    /// path, from the RawStmt to the Integer of the first `SELECT 1`.
    fn union_all(arms: u32) -> String {
        vec!["SELECT 1"; arms as usize].join(" UNION ALL ")
    }

    /// Fails if the limit in libpg_query is not [SQL_TREE_MAX_DEPTH], for
    /// example after a new copy of libpg_query loses the change. upb accepts
    /// a path of `limit - 1` messages under the root message.
    #[test]
    fn libpg_query_refuses_a_tree_deeper_than_the_limit() {
        let source = |file| {
            let path = format!(
                "{}/pg_query/libpg_query/src/{file}",
                env!("CARGO_MANIFEST_DIR")
            );
            std::fs::read_to_string(path).unwrap()
        };
        let limit = format!("#define PG_QUERY_SQL_ENCODE_MAX_DEPTH {SQL_TREE_MAX_DEPTH}\n");
        assert!(source("pg_query_internal.h").contains(&limit));
        let encoder = source("pg_query_outfuncs_protobuf.c");
        assert!(encoder.contains("upb_EncodeOptions_MaxDepth(PG_QUERY_SQL_ENCODE_MAX_DEPTH)"));

        let parse = |arms| pg_query::parse(&union_all(arms), pg_query::ParserOptions::DEFAULT);
        let too_deep = pg_query::Error::Parse(TREE_TOO_DEEP.to_string());
        let deepest = SQL_TREE_MAX_DEPTH - 1 - 7;
        let error = on_stack(64 << 20, move || parse(deepest + 1).unwrap_err());
        assert_eq!(error, too_deep);
        assert!(matches!(
            depth_error(&error),
            Some(ParseError::Sqlstate {
                sqlstate: "54001",
                ..
            })
        ));
        // The decoder accepts each tree that libpg_query writes. libpg_query
        // also checks the stack, with a limit of 2 MiB. Without optimization,
        // its encoder uses more than 1 KiB of stack for each message, so a
        // debug build gets to this limit at about 1500 messages, and gives the
        // same error as for a tree deeper than the limit. So in a debug build,
        // only the text of the C source above checks the value of the limit.
        if !cfg!(debug_assertions) {
            on_stack(64 << 20, move || parse(deepest).map(drop).unwrap());
        }
    }

    /// The decoder checks the stack: a tree that is too deep for the stack
    /// of the thread fails with a depth error, and the thread goes on.
    /// Without the check, the decode overflows the stack and aborts the
    /// process. A parse in C on a small stack fails before the decoder runs,
    /// so the test decodes the bytes of a parse on a large stack.
    #[test]
    fn the_decoder_stops_before_the_end_of_the_stack() {
        use prost::Message;

        let bytes = on_stack(64 << 20, || {
            let sql = union_all(1000);
            let parsed = pg_query::parse(&sql, pg_query::ParserOptions::DEFAULT).unwrap();
            parsed.protobuf.encode_to_vec()
        });
        on_stack(64 << 10, move || {
            let error = pg_query::protobuf::ParseResult::decode_with_options(
                bytes.as_slice(),
                decode_options(),
            )
            .unwrap_err();
            assert!(error.is_depth_limit(), "{error}");
            let error = depth_error(&pg_query::Error::Decode(error));
            assert!(
                matches!(
                    &error,
                    Some(ParseError::Sqlstate {
                        sqlstate: "54001",
                        ..
                    })
                ),
                "{error:?}"
            );
        });
    }

    fn on_stack<T: Send + 'static>(bytes: usize, test: impl FnOnce() -> T + Send + 'static) -> T {
        std::thread::Builder::new()
            .stack_size(bytes)
            .spawn(test)
            .unwrap()
            .join()
            .unwrap()
    }
}
