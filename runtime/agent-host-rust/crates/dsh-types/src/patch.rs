use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// Use `#[serde(default, skip_serializing_if = "Patch::is_missing")]` on fields.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub enum Patch<T> {
    #[default]
    Missing,
    Null,
    Value(T),
}
impl<T> Patch<T> {
    pub fn is_missing(&self) -> bool {
        matches!(self, Self::Missing)
    }
}
impl<T: Serialize> Serialize for Patch<T> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Missing => Err(serde::ser::Error::custom(
                "missing patch fields must be skipped",
            )),
            Self::Null => s.serialize_none(),
            Self::Value(v) => v.serialize(s),
        }
    }
}
impl<'de, T: Deserialize<'de>> Deserialize<'de> for Patch<T> {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Ok(Option::<T>::deserialize(d)?.map_or(Self::Null, Self::Value))
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[derive(Serialize, Deserialize)]
    struct Change {
        #[serde(default, skip_serializing_if = "Patch::is_missing")]
        who: Patch<String>,
    }
    #[test]
    fn assignment_round_trip() {
        for (json, expected) in [
            ("{}", Patch::Missing),
            (r#"{"who":null}"#, Patch::Null),
            (r#"{"who":""}"#, Patch::Value(String::new())),
            (r#"{"who":"张"}"#, Patch::Value("张".into())),
        ] {
            let c: Change = serde_json::from_str(json).unwrap();
            assert_eq!(c.who, expected);
            assert_eq!(serde_json::to_string(&c).unwrap(), json);
        }
    }
    #[test]
    fn never_coerces_invalid_values_or_writes_missing_as_null() {
        assert!(serde_json::from_str::<Change>(r#"{"who":5}"#).is_err());
        assert!(serde_json::to_string(&Patch::<u8>::Missing).is_err());
    }
}
