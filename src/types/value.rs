//! Validated JSON shared by Variable, Map and List operations, state and return values.

use std::{fmt::Display, sync::Arc};

use serde::{
    Serialize,
    de::{DeserializeOwned, IgnoredAny},
};

use crate::errors::{datatypes::DatatypeError, messages::value as msg};

/// An input to a Variable, Map or List write.
///
/// Pass an owned or borrowed serializable Rust value, wrap JSON text or bytes in
/// [`QJson`], or reuse an owned or borrowed [`QValue`]. A plain byte
/// slice serializes as an array of integers.
pub trait IntoQValue {
    /// Prepares one validated value before the write takes the datatype lock.
    ///
    /// # Errors
    ///
    /// Returns [`DatatypeError::ValueConversion`] if encoding or validation fails.
    fn into_q_value(self) -> Result<QValue, DatatypeError>;
}

impl<T: Serialize> IntoQValue for T {
    fn into_q_value(self) -> Result<QValue, DatatypeError> {
        QValue::encode(&self)
    }
}

/// JSON text or bytes to validate when writing a value.
///
/// Wrap a `&str`, `String`, byte slice, or `Vec<u8>` to preserve the exact JSON
/// representation. The write checks for one UTF-8 JSON value. Use
/// [`QValue::try_from`] to validate once and share the buffer across writes.
///
/// ```
/// use qortoo::{IntoQValue, QJson};
///
/// assert_eq!("123".into_q_value()?.as_str(), r#""123""#);
/// assert_eq!(QJson("123").into_q_value()?.as_str(), "123");
/// assert!(QJson("1 2").into_q_value().is_err());
/// # Ok::<(), qortoo::DatatypeError>(())
/// ```
#[derive(Clone, Copy)]
pub struct QJson<T>(pub T);

impl<T: AsRef<[u8]>> IntoQValue for QJson<T> {
    fn into_q_value(self) -> Result<QValue, DatatypeError> {
        (&self).into_q_value()
    }
}

impl<T: AsRef<[u8]>> IntoQValue for &QJson<T> {
    fn into_q_value(self) -> Result<QValue, DatatypeError> {
        QValue::try_from(self.0.as_ref())
    }
}

impl IntoQValue for QValue {
    fn into_q_value(self) -> Result<QValue, DatatypeError> {
        Ok(self)
    }
}

impl IntoQValue for &QValue {
    fn into_q_value(self) -> Result<QValue, DatatypeError> {
        Ok(self.clone())
    }
}

/// One immutable UTF-8 JSON value shared by reads and writes.
///
/// Clones share the original bytes. Equality compares bytes, including whitespace.
/// Decoding is explicit. A conversion error leaves an earlier successful write
/// in place unless you propagate the error from a transaction callback.
///
/// # Examples
///
/// ```
/// use qortoo::{Client, QValue};
/// let client = Client::builder("example", "writer").build_and_open().unwrap();
/// let variable = client.create_datatype("score").build_variable().unwrap();
/// variable.set(qortoo::QJson(b" 42 ")).unwrap();
/// let previous: QValue = variable.set(43).unwrap();
/// assert_eq!(previous.as_str(), " 42 ");
/// assert_eq!(previous.deserialize::<u32>().unwrap(), 42);
/// ```
#[derive(Clone, PartialEq, Eq)]
pub struct QValue(Arc<[u8]>);

impl TryFrom<Arc<[u8]>> for QValue {
    type Error = DatatypeError;

    fn try_from(bytes: Arc<[u8]>) -> Result<Self, Self::Error> {
        validate_json_str(&bytes)?;
        Ok(Self(bytes))
    }
}

impl TryFrom<&[u8]> for QValue {
    type Error = DatatypeError;

    fn try_from(bytes: &[u8]) -> Result<Self, Self::Error> {
        validate_json_str(bytes)?;
        Ok(Self(bytes.into()))
    }
}

impl std::ops::Deref for QValue {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        &self.0
    }
}

impl std::fmt::Debug for QValue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("QValue").field("size", &self.len()).finish()
    }
}

impl QValue {
    /// Borrows the original JSON bytes without copying.
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    /// Decodes the stored JSON into a dynamic value.
    ///
    /// # Errors
    ///
    /// Returns [`DatatypeError::ValueConversion`] if the JSON cannot be represented
    /// as a [`serde_json::Value`], for example a number outside its supported range.
    pub fn to_value(&self) -> Result<serde_json::Value, DatatypeError> {
        self.deserialize()
    }

    /// Decodes the stored JSON directly into the requested type.
    ///
    /// # Errors
    ///
    /// Returns [`DatatypeError::ValueConversion`] if the JSON cannot decode as `T`.
    pub fn deserialize<T: DeserializeOwned>(&self) -> Result<T, DatatypeError> {
        serde_json::from_slice(self.as_bytes())
            .map_err(|error| value_conversion_error(msg::DECODE, error))
    }

    pub(crate) fn encode<T: Serialize + ?Sized>(value: &T) -> Result<Self, DatatypeError> {
        let json = serde_json::to_string(value)
            .map_err(|error| value_conversion_error(msg::ENCODE, error))?;
        // String guarantees UTF-8, but a custom Serialize can emit incomplete JSON.
        validate_json(&json)?;
        Ok(Self(json.as_bytes().into()))
    }

    /// Borrows the original JSON text, including whitespace and escapes.
    pub fn as_str(&self) -> &str {
        // SAFETY: Raw inputs pass UTF-8 validation and encoded inputs come from String.
        // The private Arc is immutable and callers only receive shared references.
        unsafe { std::str::from_utf8_unchecked(&self.0) }
    }

    #[cfg(test)]
    pub(crate) fn as_shared(&self) -> &Arc<[u8]> {
        &self.0
    }
}

/// Validates exactly one UTF-8 JSON value and borrows its original text unchanged.
///
/// Property order, number formatting, and string escapes are preserved exactly;
/// the input is never reserialized.
fn validate_json_str(bytes: &[u8]) -> Result<&str, DatatypeError> {
    // `serde_json` skips UTF-8 validation of string contents when the value is ignored,
    // so the whole input is checked here first; `from_str` then rejects anything that
    // is not exactly one value, trailing content included.
    let json =
        std::str::from_utf8(bytes).map_err(|error| value_conversion_error(msg::DECODE, error))?;
    validate_json(json)?;
    Ok(json)
}

fn validate_json(json: &str) -> Result<(), DatatypeError> {
    serde_json::from_str::<IgnoredAny>(json)
        .map(|_| ())
        .map_err(|error| value_conversion_error(msg::DECODE, error))
}

fn value_conversion_error(direction: &str, error: impl Display) -> DatatypeError {
    DatatypeError::ValueConversion(msg::conversion(direction, error))
}

#[cfg(test)]
mod tests {
    use serde::{Deserialize, Serialize};
    use serde_json::{Value, json};

    use super::*;

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    struct Profile {
        name: String,
        age: u32,
        tags: Vec<String>,
    }

    fn sample_profile() -> Profile {
        Profile {
            name: "qortoo".to_string(),
            age: 3,
            tags: vec!["crdt".to_string(), "lww".to_string()],
        }
    }

    #[test]
    fn can_borrow_original_json_text_from_validated_bytes() {
        let text = "  [\"한글\", 1.00]\n";
        let shared: Arc<[u8]> = text.as_bytes().into();
        for value in [
            QValue::try_from(text.as_bytes()).unwrap(),
            QValue::try_from(shared).unwrap(),
        ] {
            assert_eq!(value.as_str(), text);
            assert_eq!(value.as_str().as_ptr(), value.as_shared().as_ptr());
        }
        for invalid in [b"\"\xff\"".as_slice(), b"1 2", b"{"] {
            assert!(matches!(
                QValue::try_from(invalid),
                Err(DatatypeError::ValueConversion(_))
            ));
        }
    }

    #[test]
    fn can_round_trip_struct_values() {
        let encoded = QValue::encode(&sample_profile()).unwrap();
        let decoded: Profile = encoded.deserialize().unwrap();
        assert_eq!(decoded, sample_profile());
    }

    #[test]
    fn can_round_trip_scalar_array_and_null_values() {
        let encoded = QValue::encode(&42_i64).unwrap();
        assert_eq!(encoded.deserialize::<i64>().unwrap(), 42);

        let encoded = QValue::encode("text").unwrap();
        assert_eq!(encoded.deserialize::<String>().unwrap(), "text");

        let encoded = QValue::encode(&[true, false]).unwrap();
        assert_eq!(
            encoded.deserialize::<Vec<bool>>().unwrap(),
            vec![true, false]
        );

        let encoded = QValue::encode(&Value::Null).unwrap();
        assert_eq!(&*encoded, b"null");
        assert_eq!(encoded.deserialize::<Value>().unwrap(), Value::Null);
    }

    #[test]
    fn can_encode_compact_json_bytes() {
        let encoded = QValue::encode(&json!({"a": 1, "b": [true, null]})).unwrap();
        assert_eq!(&*encoded, br#"{"a":1,"b":[true,null]}"#);
    }

    #[test]
    fn can_decode_null_into_nullable_destinations() {
        let null = QValue::encode(&Value::Null).unwrap();
        assert_eq!(null.deserialize::<Option<Profile>>().unwrap(), None);
        assert_eq!(null.to_value().unwrap(), Value::Null);
    }

    #[test]
    fn can_reject_null_for_non_nullable_destination() {
        let error = QValue::encode(&Value::Null)
            .unwrap()
            .deserialize::<Profile>()
            .unwrap_err();
        assert_eq!(error, DatatypeError::ValueConversion(String::new()));
    }

    fn non_string_key_map() -> std::collections::BTreeMap<(u8, u8), &'static str> {
        std::collections::BTreeMap::from([((1, 2), "x")])
    }

    #[test]
    fn can_reject_value_that_fails_to_encode() {
        let error = QValue::encode(&non_string_key_map()).unwrap_err();
        assert_eq!(error, DatatypeError::ValueConversion(String::new()));
    }

    #[test]
    fn can_reject_a_serialized_map_with_a_missing_value() {
        struct MissingValue;

        impl Serialize for MissingValue {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                use serde::ser::SerializeMap;

                let mut map = serializer.serialize_map(Some(1))?;
                map.serialize_key("key")?;
                map.end()
            }
        }

        assert!(matches!(
            MissingValue.into_q_value(),
            Err(DatatypeError::ValueConversion(_))
        ));
    }

    #[test]
    fn can_reject_input_that_is_not_exactly_one_json_value() {
        for bytes in [
            b"".as_slice(),
            b"{\"a\":".as_slice(),
            b"1 2".as_slice(),
            b"null null".as_slice(),
            b"\xff".as_slice(),
            b"\"\xff\"".as_slice(),
        ] {
            let error = QValue::try_from(bytes).unwrap_err();
            assert_eq!(error, DatatypeError::ValueConversion(String::new()));

            let error = QValue::try_from(Arc::<[u8]>::from(bytes)).unwrap_err();
            assert_eq!(error, DatatypeError::ValueConversion(String::new()));
        }
    }

    #[test]
    fn can_return_valid_json_bytes_unchanged() {
        let input = br#"{ "b": 2, "a": 1 }"#;
        assert!(std::ptr::eq(
            validate_json_str(input).unwrap().as_bytes(),
            input
        ));
    }

    #[test]
    fn can_report_conversion_direction_in_the_message() {
        let DatatypeError::ValueConversion(message) =
            QValue::encode(&non_string_key_map()).unwrap_err()
        else {
            panic!("expected ValueConversion");
        };
        assert!(message.starts_with("encode: "));

        let DatatypeError::ValueConversion(message) = QValue::try_from(b"".as_slice()).unwrap_err()
        else {
            panic!("expected ValueConversion");
        };
        assert!(message.starts_with("decode: "));
    }
}
