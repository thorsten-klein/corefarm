//! Pools: an initiator uses one, a helper can be in several. The list of a
//! helper is one text with commas, for example `release,default`.

use crate::state::DEFAULT_POOL;

/// Most pools of one helper.
pub const MAX_POOLS: usize = 16;

/// The names in a pool list.
pub fn names(pools: &str) -> impl Iterator<Item = &str> {
    pools.split(',').map(str::trim).filter(|p| !p.is_empty())
}

/// The list without spaces, empty names and duplicates. An empty one is `default`.
pub fn clean(pools: &str) -> String {
    let mut list: Vec<&str> = Vec::new();
    for p in names(pools) {
        if !list.contains(&p) {
            list.push(p);
        }
    }
    if list.is_empty() { DEFAULT_POOL.into() } else { list.join(",") }
}

/// Whether `pool` is in the list `pools`.
pub fn contains(pools: &str, pool: &str) -> bool {
    names(pools).any(|p| p == pool)
}

/// Pool names are short, without spaces or markup.
pub fn valid_name(p: &str) -> bool {
    !p.is_empty() && p.len() <= 64 && p.chars().all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
}

/// Whether a list has 1 to [`MAX_POOLS`] valid names.
pub fn valid_list(pools: &str) -> bool {
    (1..=MAX_POOLS).contains(&names(pools).count()) && names(pools).all(valid_name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_are_cleaned() {
        assert_eq!(clean(" release, default,,release "), "release,default");
        assert_eq!(clean(""), "default");
        assert_eq!(clean(" , "), "default");
    }

    #[test]
    fn finds_a_pool_in_a_list() {
        assert!(contains("a,b", "b"));
        assert!(!contains("a,b", "c"));
        assert!(!contains("ab", "a"));
    }

    #[test]
    fn names_are_checked() {
        assert!(valid_name("gpu-1.x_y") && valid_name(&"x".repeat(64)));
        for bad in ["", "a b", "<b>", "a,b", &"x".repeat(65)] {
            assert!(!valid_name(bad), "{bad}");
        }
        let list = |n: usize| (0..n).map(|i| i.to_string()).collect::<Vec<_>>().join(",");
        assert!(valid_list("default") && valid_list("rel-1.0, my_pool") && valid_list(&list(MAX_POOLS)));
        for bad in ["", ",", "a,<b>", &list(MAX_POOLS + 1)] {
            assert!(!valid_list(bad), "{bad}");
        }
    }
}
