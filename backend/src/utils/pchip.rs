/// PCHIP (Piecewise Cubic Hermite Interpolating Polynomial) interpolation.
///
/// Port of SciPy's `PchipInterpolator`. Guarantees monotonicity-preserving
/// interpolation — if input data is monotonically increasing, the interpolant
/// is guaranteed to be monotonically increasing too (no overshoot/undershoot).
///
/// This is critical for trajectory interpolation where distance must only
/// increase over time.
/// Stores precomputed cubic polynomial derivative coefficients for each segment.
///
/// For segment `i` (between x[i] and x[i+1]), the derivative is evaluated as:
///   s = (x_eval - x[i]) / h[i]      (normalized to [0, 1])
///   dy/dx = (c1[i] + 2*c2[i]*s + 3*c3[i]*s^2) / h[i]
pub struct PchipInterpolator {
    /// Breakpoints (sorted, ascending)
    x: Vec<f64>,
    /// Polynomial coefficients per segment (len = n-1 each)
    c1: Vec<f64>,
    c2: Vec<f64>,
    c3: Vec<f64>,
}

fn slopes_and_increments(x: &[f64], y: &[f64]) -> anyhow::Result<(Vec<f64>, Vec<f64>, Vec<f64>)> {
    if x.len() != y.len() {
        anyhow::bail!("x and y must have the same length");
    }
    let n = x.len();
    if n < 2 {
        anyhow::bail!("need at least 2 data points");
    }
    if !x.iter().all(|v| v.is_finite()) || !y.iter().all(|v| v.is_finite()) {
        anyhow::bail!("x and y values must be finite");
    }

    let mut h = Vec::with_capacity(n - 1);
    let mut dk = Vec::with_capacity(n - 1);
    for i in 0..n - 1 {
        let hi = x[i + 1] - x[i];
        if hi <= 0.0 {
            anyhow::bail!(
                "x values must be strictly increasing: x[{i}]={} >= x[{}]={}",
                x[i],
                i + 1,
                x[i + 1]
            );
        }
        h.push(hi);
        dk.push((y[i + 1] - y[i]) / hi);
    }

    let d = PchipInterpolator::compute_derivatives(&h, &dk, n);
    Ok((h, dk, d))
}

/// Compute Fritsch-Carlson PCHIP endpoint slopes without allocating cubic coefficients.
pub fn pchip_slopes(x: &[f64], y: &[f64]) -> anyhow::Result<Vec<f64>> {
    Ok(slopes_and_increments(x, y)?.2)
}

impl PchipInterpolator {
    /// Create a new PCHIP interpolator from matched x and y data.
    ///
    /// # Errors
    /// Returns an error if `x.len() != y.len()`, `x.len() < 2`, or values are non-finite.
    pub fn try_new(x: &[f64], y: &[f64]) -> anyhow::Result<Self> {
        let (h, dk, d) = slopes_and_increments(x, y)?;
        let m = x.len() - 1;
        let mut c1 = Vec::with_capacity(m);
        let mut c2 = Vec::with_capacity(m);
        let mut c3 = Vec::with_capacity(m);

        for i in 0..m {
            c1.push(d[i] * h[i]);
            let c2_val = 3.0 * dk[i] * h[i] - 2.0 * d[i] * h[i] - d[i + 1] * h[i];
            let c3_val = d[i] * h[i] + d[i + 1] * h[i] - 2.0 * dk[i] * h[i];
            c2.push(c2_val);
            c3.push(c3_val);
        }

        Ok(Self {
            x: x.to_vec(),
            c1,
            c2,
            c3,
        })
    }

    /// Compute PCHIP derivatives using the Fritsch-Carlson algorithm.
    fn compute_derivatives(h: &[f64], dk: &[f64], n: usize) -> Vec<f64> {
        let mut d = vec![0.0; n];

        if n == 2 {
            // Only one segment — use the slope
            d[0] = dk[0];
            d[1] = dk[0];
            return d;
        }

        // Interior points: three-point formula with monotonicity enforcement
        for i in 1..n - 1 {
            if dk[i - 1].signum() != dk[i].signum() || dk[i - 1] == 0.0 || dk[i] == 0.0 {
                // Different signs or zero → set derivative to zero (local extremum)
                d[i] = 0.0;
            } else {
                // Weighted harmonic mean of adjacent slopes
                let w1 = 2.0 * h[i] + h[i - 1];
                let w2 = h[i] + 2.0 * h[i - 1];
                d[i] = (w1 + w2) / (w1 / dk[i - 1] + w2 / dk[i]);
            }
        }

        // End-point derivatives: use the "not-a-knot" one-sided formula from SciPy.
        d[0] = Self::end_derivative(h[0], h[1], dk[0], dk[1]);
        d[n - 1] = Self::end_derivative(h[n - 2], h[n - 3], dk[n - 2], dk[n - 3]);

        d
    }

    /// One-sided three-point estimate for the derivative at an endpoint.
    /// Matches SciPy's `_edge_case` implementation.
    fn end_derivative(h0: f64, h1: f64, d0: f64, d1: f64) -> f64 {
        // Non-centered three-point formula adjusted for non-uniform spacing
        let val = ((2.0 * h0 + h1) * d0 - h0 * d1) / (h0 + h1);

        // If val and d0 have different signs, set to zero
        if val.signum() != d0.signum() {
            return 0.0;
        }

        // If d0 and d1 have different signs, and |val| > 3*|d0|, clamp
        if d0.signum() != d1.signum() && val.abs() > 3.0 * d0.abs() {
            return 3.0 * d0;
        }

        val
    }

    /// Evaluate the derivative of the interpolant at a single point.
    ///
    /// Returns `None` if `x_eval` is outside the interpolation domain.
    pub fn evaluate_derivative(&self, x_eval: f64) -> Option<f64> {
        if x_eval.is_nan() {
            return None;
        }
        let n = self.x.len();

        // Handle exact boundaries
        if (x_eval - self.x[0]).abs() < 1e-12 {
            let h = self.x[1] - self.x[0];
            return Some(self.c1[0] / h);
        }
        if (x_eval - self.x[n - 1]).abs() < 1e-12 {
            let seg = n - 2;
            let h = self.x[seg + 1] - self.x[seg];
            return Some((self.c1[seg] + 2.0 * self.c2[seg] + 3.0 * self.c3[seg]) / h);
        }

        // Out of bounds
        if x_eval < self.x[0] || x_eval > self.x[n - 1] {
            return None;
        }

        // Binary search for the segment
        let seg = match self.x.binary_search_by(|v| v.partial_cmp(&x_eval).unwrap()) {
            Ok(i) => i.min(n - 2),
            Err(i) => (i - 1).min(n - 2),
        };

        let h = self.x[seg + 1] - self.x[seg];
        let s = (x_eval - self.x[seg]) / h;

        Some((self.c1[seg] + 2.0 * self.c2[seg] * s + 3.0 * self.c3[seg] * s * s) / h)
    }
}

#[cfg(test)]
#[path = "tests/pchip.rs"]
mod tests;
