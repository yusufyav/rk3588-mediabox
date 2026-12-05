//! The float arithmetic the reference engine was written in.
//!
//! The sync and eligibility engines' answers are compared to thresholds and
//! kept on disk; a different last bit can flip a decision or a cache entry.
//! So the three Python operations whose result is not the obvious Rust one
//! are reproduced exactly:
//!
//! * `sum()` of floats is not left-to-right addition since CPython 3.12: it
//!   is Neumaier's compensated summation (`Python/bltinmodule.c`, `cs_add`).
//!   The appliance runs 3.13 and the host 3.14; both do this.
//! * `round(x)` rounds half to even; `round(x, n)` rounds the *exact* binary
//!   value to `n` decimals, half to even (`_Py_dg_dtoa` mode 3). Rust's
//!   `{:.n}` formatting is exact and half-even too (checked: 0.125 -> 0.12,
//!   2.675 -> 2.67, 1.0005 -> 1.000), and parsing it back is the correctly
//!   rounded `float()` Python does.
//! * `max`/`min` keep the first of equals and never prefer a NaN that comes
//!   second.

/// `sum(values)` for floats, as CPython >= 3.12 computes it.
pub fn sum<I: IntoIterator<Item = f64>>(values: I) -> f64 {
    let mut hi = 0.0_f64;
    let mut lo = 0.0_f64;
    for x in values {
        let t = hi + x;
        if hi.abs() >= x.abs() {
            lo += (hi - t) + x;
        } else {
            lo += (x - t) + hi;
        }
        hi = t;
    }
    // Neither loses the sign of a negative result nor turns an overflowed
    // sum into a NaN.
    if lo != 0.0 && lo.is_finite() {
        hi + lo
    } else {
        hi
    }
}

/// `round(x, ndigits)` for a float.
pub fn round(x: f64, ndigits: usize) -> f64 {
    if !x.is_finite() {
        return x;
    }
    format!("{x:.ndigits$}").parse().unwrap_or(x)
}

/// `round(x)`: to the nearest integer, half to even, as a float.
pub fn round_int(x: f64) -> f64 {
    x.round_ties_even()
}

/// `int(round(x))`.
pub fn round_i64(x: f64) -> i64 {
    x.round_ties_even() as i64
}

/// `max(a, b)`: `a` unless `b` is greater.
pub fn max(a: f64, b: f64) -> f64 {
    if b > a { b } else { a }
}

/// `min(a, b)`: `a` unless `b` is less.
pub fn min(a: f64, b: f64) -> f64 {
    if b < a { b } else { a }
}

/// Python's ordering of floats for `sorted()`: NaN never occurs in these
/// engines' data; it is ordered last rather than panicking.
pub fn order(a: &f64, b: &f64) -> std::cmp::Ordering {
    a.partial_cmp(b)
        .unwrap_or_else(|| a.is_nan().cmp(&b.is_nan()))
}

/// `sorted(values)`.
pub fn sorted(values: impl IntoIterator<Item = f64>) -> Vec<f64> {
    let mut found: Vec<f64> = values.into_iter().collect();
    found.sort_by(order);
    found
}

/// The engines' `_median`: the middle of the sorted values, or the mean of
/// the two middle ones.
pub fn median(values: &[f64]) -> f64 {
    let ordered = sorted(values.iter().copied());
    let middle = ordered.len() / 2;
    if ordered.len() % 2 == 1 {
        ordered[middle]
    } else {
        (ordered[middle - 1] + ordered[middle]) / 2.0
    }
}

/// `math.log10(math.comb(n, k))`: the binomial exactly, then converted to
/// the nearest float (ties to even, as `PyLong_AsDouble`) before `log10`.
pub fn log10_comb(n: u64, k: u64) -> f64 {
    if k > n {
        return f64::NEG_INFINITY;
    }
    let k = k.min(n - k);
    let mut value: u128 = 1;
    for i in 0..k {
        let Some(next) = value.checked_mul(u128::from(n - i)) else {
            // Past ~120 windows, which no caller sends (the service listens
            // to at most 40): the sum of logs, a few ulps from exact.
            return (0..k)
                .map(|i| ((n - i) as f64).log10() - ((i + 1) as f64).log10())
                .sum();
        };
        value = next / u128::from(i + 1);
    }
    (value as f64).log10()
}

/// The index of the first greatest value: `max(range(len(v)), key=v.__getitem__)`.
pub fn argmax(values: &[f64]) -> usize {
    let mut best = 0;
    for (index, value) in values.iter().enumerate().skip(1) {
        if *value > values[best] {
            best = index;
        }
    }
    best
}

unsafe extern "C" {
    // The C library's `pow`, which Python's `float.__pow__` calls. For an
    // exponent of 2 it is within half an ulp of `x * x` but is not defined to
    // be it; the reference squares with `** 2`, so this does too.
    fn pow(x: f64, y: f64) -> f64;
}

/// `x ** 2` for a float.
pub fn pow2(x: f64) -> f64 {
    // SAFETY: `pow` is a pure C function of two doubles.
    unsafe { pow(x, 2.0) }
}

/// The order Python iterates `set(values)` in, for small non-negative
/// integers inserted in the given order (CPython `Objects/setobject.c`:
/// `hash(k) == k`, linear probing nine slots then perturbation, a table of
/// eight that grows to the power of two above `used * 4` once it is three
/// fifths full, re-inserting in old slot order).
///
/// It is not ascending once a value reaches the table size: `{3, 9, 12}`
/// iterates 9, 3, 12. The sync engine reads the first and last of such a
/// set as "the first and last agreeing window", so this order is part of
/// its answer.
pub fn int_set_order(values: &[usize]) -> Vec<usize> {
    const LINEAR_PROBES: usize = 9;
    const PERTURB_SHIFT: u32 = 5;
    fn insert(table: &mut [Option<usize>], value: usize) {
        let mask = table.len() - 1;
        let mut perturb = value;
        let mut i = value & mask;
        loop {
            let probes = if i + LINEAR_PROBES <= mask {
                LINEAR_PROBES
            } else {
                0
            };
            for j in 0..=probes {
                if table[i + j].is_none() {
                    table[i + j] = Some(value);
                    return;
                }
            }
            perturb >>= PERTURB_SHIFT;
            i = (i.wrapping_mul(5).wrapping_add(1).wrapping_add(perturb)) & mask;
        }
    }
    let mut table: Vec<Option<usize>> = vec![None; 8];
    let mut used = 0usize;
    for &value in values {
        if table.contains(&Some(value)) {
            continue;
        }
        insert(&mut table, value);
        used += 1;
        let mask = table.len() - 1;
        if used * 5 >= mask * 3 {
            let wanted = if used > 50_000 { used * 2 } else { used * 4 };
            let mut size = 8;
            while size <= wanted {
                size <<= 1;
            }
            let old = std::mem::replace(&mut table, vec![None; size]);
            for value in old.into_iter().flatten() {
                insert(&mut table, value);
            }
        }
    }
    table.into_iter().flatten().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rounding_is_python_rounding() {
        assert_eq!(round(0.125, 2), 0.12);
        assert_eq!(round(0.375, 2), 0.38);
        assert_eq!(round(2.675, 2), 2.67);
        assert_eq!(round(1.0005, 3), 1.0);
        assert_eq!(round_int(2.5), 2.0);
        assert_eq!(round_int(3.5), 4.0);
        assert_eq!(round_int(-0.5), -0.0);
    }

    #[test]
    fn a_sum_is_compensated() {
        // Left to right this is 0.0; CPython >= 3.12 answers 1.0
        // (`sum([1e16, 1.0, -1e16])`, documented in "What's New in 3.12").
        assert_eq!(sum([1e16, 1.0, -1e16]), 1.0);
        // And `sum([0.1] * 10) == 1.0` there, which plain addition misses.
        assert_eq!(sum([0.1; 10]), 1.0);
    }

    #[test]
    fn small_int_sets_iterate_as_cpython_lays_them_out() {
        // Below the table size the order is ascending ...
        assert_eq!(int_set_order(&[0, 1, 2, 5]), [0, 1, 2, 5]);
        // ... past it, a value lands at `value & mask`: in a table of 8,
        // 9 is in slot 1 and 12 in slot 4.
        assert_eq!(int_set_order(&[3, 9, 12]), [9, 3, 12]);
        // Five values grow the table to 32 (5 * 5 >= 7 * 3, 5 * 4 = 20);
        // 34 lands in slot 2 there, ahead of 20..23.
        assert_eq!(int_set_order(&[20, 21, 22, 23, 34]), [34, 20, 21, 22, 23]);
    }

    #[test]
    fn binomials() {
        assert_eq!(log10_comb(10, 3), 120f64.log10());
        assert_eq!(log10_comb(40, 20), 137_846_528_820f64.log10());
    }
}
