// Serde's derived struct visitor also accepts fields by position. Request a
// JSON object first, then feed its original map to the derived field parser.
// Going through serde_json::Value would lose duplicate keys and source locations.
macro_rules! deserialize_object {
    ($($ty:ident),+ $(,)?) => {$(
        impl<'de> serde::Deserialize<'de> for $ty {
            fn deserialize<D: serde::Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
                struct Object;
                impl<'de> serde::de::Visitor<'de> for Object {
                    type Value = $ty;

                    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                        f.write_str(concat!("a JSON object for ", stringify!($ty)))
                    }

                    fn visit_map<M: serde::de::MapAccess<'de>>(self, map: M) -> Result<$ty, M::Error> {
                        $ty::deserialize(serde::de::value::MapAccessDeserializer::new(map))
                    }
                }
                de.deserialize_map(Object)
            }
        }
    )+};
}

// With #[serde(remote = "Self")] both derives generate inherent functions.
macro_rules! config_object {
    ($($ty:ident),+ $(,)?) => {
        $crate::object::deserialize_object!($($ty),+);
        $(
            impl serde::Serialize for $ty {
                fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                    Self::serialize(self, serializer)
                }
            }
        )+
    };
}

pub(crate) use {config_object, deserialize_object};
