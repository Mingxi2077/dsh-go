use serde::{Deserialize, Deserializer, Serialize};

#[derive(Serialize, Deserialize)]
pub struct HostJsonV1 {
    #[serde(deserialize_with = "version_one")]
    pub v: u8,
    pub url: String,
    pub token: String,
    pub pid: u32,
    pub version: String,
    pub build: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub program: Option<std::path::PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executable: Option<std::path::PathBuf>,
}
fn version_one<'de, D: Deserializer<'de>>(d: D) -> Result<u8, D::Error> {
    match u8::deserialize(d)? {
        1 => Ok(1),
        _ => Err(serde::de::Error::custom("unsupported host.json version")),
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn exact_metadata_shape() {
        let mut data = serde_json::json!({"v":1,"url":"http://127.0.0.1:3210","token":"test","pid":1234,"version":"2.1.0","build":"local"});
        let meta: HostJsonV1 = serde_json::from_value(data.clone()).unwrap();
        assert_eq!(serde_json::to_value(meta).unwrap(), data);
        data["v"] = 2.into();
        assert!(serde_json::from_value::<HostJsonV1>(data).is_err());
    }
}
