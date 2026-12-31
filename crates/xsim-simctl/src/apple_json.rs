//! JSON as Apple's `simctl` prints it: a space before each colon, `\/` for a slash and an empty line in
//! an empty group. Scripts that search the text of a list depend on this form.

use std::io;

use serde::Serialize;
use serde_json::ser::{Formatter, PrettyFormatter};

use crate::execute::SimctlOutcome;

/// Whether a slash is printed as `\/`, or as it is with `--no-escape-slashes`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Slashes {
    Escaped,
    Plain,
}

struct AppleFormatter {
    pretty: PrettyFormatter<'static>,
    slashes: Slashes,
    /// How deep the group is that is being written.
    depth: usize,
    /// Whether the group that is being written has no entry yet.
    empty: bool,
}

impl AppleFormatter {
    fn open(&mut self) {
        self.depth = self.depth.saturating_add(1);
        self.empty = true;
    }

    /// `PrettyFormatter` closes an empty group on the same line.
    fn close<W: ?Sized + io::Write>(&mut self, writer: &mut W) -> io::Result<()> {
        self.depth = self.depth.saturating_sub(1);
        if self.empty {
            writer.write_all(b"\n\n")?;
            for _ in 0..self.depth {
                writer.write_all(b"  ")?;
            }
        }
        self.empty = false;
        Ok(())
    }
}

impl Formatter for AppleFormatter {
    fn write_string_fragment<W: ?Sized + io::Write>(
        &mut self,
        writer: &mut W,
        fragment: &str,
    ) -> io::Result<()> {
        if self.slashes == Slashes::Plain {
            return writer.write_all(fragment.as_bytes());
        }
        for (index, part) in fragment.split('/').enumerate() {
            if index > 0 {
                writer.write_all(br"\/")?;
            }
            writer.write_all(part.as_bytes())?;
        }
        Ok(())
    }

    fn begin_array<W: ?Sized + io::Write>(&mut self, writer: &mut W) -> io::Result<()> {
        self.open();
        self.pretty.begin_array(writer)
    }

    fn end_array<W: ?Sized + io::Write>(&mut self, writer: &mut W) -> io::Result<()> {
        self.close(writer)?;
        self.pretty.end_array(writer)
    }

    fn begin_array_value<W: ?Sized + io::Write>(
        &mut self,
        writer: &mut W,
        first: bool,
    ) -> io::Result<()> {
        self.pretty.begin_array_value(writer, first)
    }

    fn end_array_value<W: ?Sized + io::Write>(&mut self, writer: &mut W) -> io::Result<()> {
        self.empty = false;
        self.pretty.end_array_value(writer)
    }

    fn begin_object<W: ?Sized + io::Write>(&mut self, writer: &mut W) -> io::Result<()> {
        self.open();
        self.pretty.begin_object(writer)
    }

    fn end_object<W: ?Sized + io::Write>(&mut self, writer: &mut W) -> io::Result<()> {
        self.close(writer)?;
        self.pretty.end_object(writer)
    }

    fn begin_object_key<W: ?Sized + io::Write>(
        &mut self,
        writer: &mut W,
        first: bool,
    ) -> io::Result<()> {
        self.pretty.begin_object_key(writer, first)
    }

    fn begin_object_value<W: ?Sized + io::Write>(&mut self, writer: &mut W) -> io::Result<()> {
        writer.write_all(b" : ")
    }

    fn end_object_value<W: ?Sized + io::Write>(&mut self, writer: &mut W) -> io::Result<()> {
        self.empty = false;
        self.pretty.end_object_value(writer)
    }
}

/// `value` as text with a newline at the end.
fn text<T: Serialize>(value: &T, slashes: Slashes) -> Result<String, String> {
    let mut out = Vec::with_capacity(4096);
    let formatter = AppleFormatter {
        pretty: PrettyFormatter::new(),
        slashes,
        depth: 0,
        empty: false,
    };
    let mut serializer = serde_json::Serializer::with_formatter(&mut out, formatter);
    value
        .serialize(&mut serializer)
        .map_err(|err| err.to_string())?;
    out.push(b'\n');
    String::from_utf8(out).map_err(|err| err.to_string())
}

pub(crate) fn outcome<T: Serialize>(value: &T, slashes: Slashes) -> SimctlOutcome {
    match text(value, slashes) {
        Ok(text) => SimctlOutcome::ok_text(text),
        Err(err) => SimctlOutcome::err(1, format!("JSON serialization failed: {err}")),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn looks_like_the_output_of_a_mac() {
        let value = json!({
            "devices": {"com.apple.CoreSimulator.SimRuntime.iOS-26-5": [
                {"dataPath": "/Users/me/data", "isAvailable": true, "name": "A \"b\" \\ é"},
                {"dataPathSize": 7},
            ]},
            "empty": [[], {}],
            "pairs": {},
        });
        let expected = r#"{
  "devices" : {
    "com.apple.CoreSimulator.SimRuntime.iOS-26-5" : [
      {
        "dataPath" : "\/Users\/me\/data",
        "isAvailable" : true,
        "name" : "A \"b\" \\ é"
      },
      {
        "dataPathSize" : 7
      }
    ]
  },
  "empty" : [
    [

    ],
    {

    }
  ],
  "pairs" : {

  }
}
"#;
        let escaped = text(&value, Slashes::Escaped).unwrap();
        assert_eq!(escaped, expected);
        let plain = text(&value, Slashes::Plain).unwrap();
        assert_eq!(plain, expected.replace(r"\/", "/"));
        for form in [escaped, plain] {
            let back: serde_json::Value = serde_json::from_str(&form).unwrap();
            assert_eq!(back, value);
        }
    }

    #[test]
    fn a_slash_at_the_edges_and_an_empty_value_stay_right() {
        for (value, expected) in [
            (json!("/"), "\"\\/\"\n"),
            (json!("//a/"), "\"\\/\\/a\\/\"\n"),
            (json!(""), "\"\"\n"),
            (json!({}), "{\n\n}\n"),
            (json!([]), "[\n\n]\n"),
            (json!(null), "null\n"),
        ] {
            assert_eq!(text(&value, Slashes::Escaped).unwrap(), expected);
        }
    }
}
