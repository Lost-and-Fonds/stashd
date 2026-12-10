macro_rules! uuid_ids {
    // The short form retains parsing for IDs used at application boundaries.
    ($visibility:vis $($name:ident),+ $(,)?) => {
        $crate::identifiers::uuid_ids!($visibility, pub(crate), $($name),+);

        $(
            impl std::str::FromStr for $name {
                type Err = uuid::Error;

                fn from_str(value: &str) -> Result<Self, Self::Err> {
                    value.parse().map(Self)
                }
            }
        )+
    };

    ($visibility:vis, $field_visibility:vis, $($name:ident),+ $(,)?) => {$(
        #[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, serde::Serialize, serde::Deserialize, laravel::Newtype)]
        #[serde(transparent)]
        $visibility struct $name($field_visibility uuid::Uuid);

        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                self.0.fmt(f)
            }
        }
    )+};
}

pub(crate) use uuid_ids;
