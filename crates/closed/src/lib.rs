//! closed sets: enums whose every variant is listed once, beside what each one carries, so a list
//! of every variant, and a column of what each means, can't leave one out.

/// what every closed set gives generic code: its variants in their list's order, and each one's
/// place in that list.
pub trait ClosedSet: Copy + 'static {
    const ALL: &'static [Self];

    fn index(self) -> usize;

    /// the first variant, in `ALL`'s order, whose `column` is `value`.
    fn find_by<V: PartialEq<W>, W>(column: impl Fn(Self) -> V, value: W) -> Option<Self> {
        Self::ALL
            .iter()
            .copied()
            .find(|&variant| column(variant) == value)
    }
}

/// a closed set whose variants have the names documents write them by.
pub trait NamedSet: ClosedSet {
    fn name(self) -> &'static str;
}

/// the variant of `T` that `text` names, or why there's none, naming every variant the set has.
pub fn named<T: NamedSet>(text: &str) -> Result<T, String> {
    T::find_by(T::name, text).ok_or_else(|| {
        let names: Vec<&str> = T::ALL.iter().map(|variant| variant.name()).collect();
        format!("{text:?} isn't one of {}", names.join(", "))
    })
}

/// an enum whose variants are given once, each with its columns, and whose `ALL` lists them.
///
/// a set that isn't serialized names its columns and their types after its name, and each variant
/// gives every column by name, in the same order. each column becomes a method of that name:
///
/// ```
/// shikumi_closed::closed_set! {
///     /// how fast a run goes.
///     pub enum Pace (name: &'static str, factor: u32) {
///         Slow => { name: "slow", factor: 1 },
///         /// twice as fast.
///         Fast => { name: "fast", factor: 2 },
///     }
/// }
///
/// assert_eq!(Pace::ALL, [Pace::Slow, Pace::Fast]);
/// assert_eq!(Pace::Fast.factor(), 2);
/// assert_eq!(Pace::Slow.index(), 0);
/// ```
///
/// a set a contract serializes, such as the finding codes, gives each variant the name documents
/// write it by, and optionally what it means for the set's reference page. it's public, derives
/// serde's traits and schemars', and has `as_str`, `named`, `Display` and, with meanings,
/// `meaning`:
///
/// ```ignore
/// shikumi_contract::closed_set! {
///     /// what kind of rule a finding broke.
///     Code {
///         /// a field the record doesn't have.
///         UnknownField = "unknown-field": "the field isn't one the record has",
///     }
/// }
/// ```
///
/// a variant carries no fields and no discriminant, so its place in `ALL` is `self as usize`.
#[macro_export]
macro_rules! closed_set {
    (
        $(#[$attr:meta])*
        $vis:vis enum $name:ident $(( $($column:ident: $type:ty),* $(,)? ))? {
            $(
                $(#[$variant_attr:meta])*
                $variant:ident $(=> { $($label:ident: $value:expr),* $(,)? })?,
            )*
        }
    ) => {
        $(#[$attr])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
        $vis enum $name {
            $($(#[$variant_attr])* $variant,)*
        }

        impl $name {
            /// every variant, in the list's order.
            $vis const ALL: &'static [Self] = &[$(Self::$variant),*];

            /// the variant's place in the list, which is also its place in `ALL`.
            $vis const fn index(self) -> usize {
                self as usize
            }
        }

        // the trait's items read the inherent ones, which keeps those in use for a set that
        // calls neither.
        impl $crate::ClosedSet for $name {
            const ALL: &'static [Self] = Self::ALL;

            fn index(self) -> usize {
                Self::index(self)
            }
        }

        $crate::closed_set! {
            @columns $vis $name
            [$($($column: $type),*)?]
            [$($variant { $($($label: $value),*)? })*]
        }
    };
    (
        $(#[$doc:meta])*
        $name:ident {
            $($(#[$variant_doc:meta])* $variant:ident = $text:literal: $meaning:expr,)*
        }
    ) => {
        $crate::closed_set! {
            $(#[$doc])*
            #[derive(serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
            pub enum $name (as_str: &'static str, meaning: &'static str) {
                $(
                    $(#[$variant_doc])*
                    #[serde(rename = $text)]
                    $variant => { as_str: $text, meaning: $meaning },
                )*
            }
        }

        $crate::closed_set!(@named $name { $($variant = $text,)* });
    };
    (
        $(#[$doc:meta])*
        $name:ident {
            $($(#[$variant_doc:meta])* $variant:ident = $text:literal,)*
        }
    ) => {
        $crate::closed_set! {
            $(#[$doc])*
            #[derive(serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
            pub enum $name (as_str: &'static str) {
                $(
                    $(#[$variant_doc])*
                    #[serde(rename = $text)]
                    $variant => { as_str: $text },
                )*
            }
        }

        $crate::closed_set!(@named $name { $($variant = $text,)* });
    };
    // one column a step: its method reads each variant's first value, which has to carry the
    // column's label, and the rest go to the next step.
    (
        @columns $vis:vis $name:ident
        [$column:ident: $type:ty $(, $rest_column:ident: $rest_type:ty)*]
        [$($variant:ident { $label:ident: $value:expr $(, $rest_label:ident: $rest_value:expr)* })*]
    ) => {
        impl $name {
            $vis const fn $column(self) -> $type {
                // a value under another column's label names a binding that doesn't exist, so it
                // fails to compile, naming it.
                let $column = ();
                match self {
                    $(Self::$variant => {
                        let () = $label;
                        $value
                    })*
                }
            }
        }

        $crate::closed_set! {
            @columns $vis $name
            [$($rest_column: $rest_type),*]
            [$($variant { $($rest_label: $rest_value),* })*]
        }
    };
    (@columns $vis:vis $name:ident [] [$($variant:ident {})*]) => {};
    (@named $name:ident { $($variant:ident = $text:literal,)* }) => {
        impl $name {
            /// the variant `text` names, as documents write it, if it's one of the list's.
            pub fn named(text: &str) -> Option<Self> {
                match text {
                    $($text => Some(Self::$variant),)*
                    _ => None,
                }
            }
        }

        impl $crate::NamedSet for $name {
            fn name(self) -> &'static str {
                self.as_str()
            }
        }

        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(self.as_str())
            }
        }
    };
}

#[cfg(test)]
mod tests {
    use super::ClosedSet;

    crate::closed_set! {
        enum Plain {
            One,
            Two,
        }
    }

    crate::closed_set! {
        #[repr(u8)]
        enum Wide (name: &'static str, weight: u32, check: fn(u32) -> bool) {
            Light => { name: "light", weight: 1, check: odd },
            Heavy => { name: "heavy", weight: 10, check: even },
        }
    }

    fn odd(value: u32) -> bool {
        !value.is_multiple_of(2)
    }

    fn even(value: u32) -> bool {
        value.is_multiple_of(2)
    }

    fn every<T: ClosedSet>() -> Vec<usize> {
        T::ALL.iter().map(|variant| variant.index()).collect()
    }

    #[test]
    fn every_variant_is_listed_in_order_with_its_place() {
        assert_eq!(Plain::ALL.len(), 2);
        assert!(Plain::ALL[0] == Plain::One && Plain::ALL[1] == Plain::Two);
        assert_eq!(every::<Plain>(), [0, 1]);
        assert_eq!(every::<Wide>(), [0, 1]);
    }

    #[test]
    fn each_column_reads_its_own_value() {
        assert_eq!(Wide::Heavy.name(), "heavy");
        assert_eq!(Wide::Light.weight(), 1);
        assert!((Wide::Light.check())(3) && (Wide::Heavy.check())(4));
        const NAME: &str = Wide::Light.name();
        assert_eq!(NAME, "light");
    }
}
