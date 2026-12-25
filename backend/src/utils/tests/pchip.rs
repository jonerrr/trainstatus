use super::*;

/// Test monotonicity preservation — non-negative derivatives and zero slope at flat knots.
#[test]
fn test_monotonicity() {
    let x = [0.0, 1.0, 2.0, 5.0, 10.0, 15.0];
    let y = [0.0, 100.0, 100.0, 500.0, 1200.0, 2000.0];
    let interp = PchipInterpolator::try_new(&x, &y).unwrap();

    assert_eq!(interp.evaluate_derivative(1.0).unwrap(), 0.0);
    assert_eq!(interp.evaluate_derivative(2.0).unwrap(), 0.0);
    let n_samples = 1000;
    for i in 0..=n_samples {
        let t = x[0] + (x[x.len() - 1] - x[0]) * (i as f64) / (n_samples as f64);
        let deriv = interp.evaluate_derivative(t).unwrap();
        assert!(deriv >= -1e-10, "Negative derivative at t={t}: {deriv}");
    }
}

/// Test two-point edge case.
#[test]
fn test_two_points() {
    let x = [0.0, 10.0];
    let y = [0.0, 100.0];
    let interp = PchipInterpolator::try_new(&x, &y).unwrap();

    assert!((interp.evaluate_derivative(0.0).unwrap() - 10.0).abs() < 1e-10);
    assert!((interp.evaluate_derivative(5.0).unwrap() - 10.0).abs() < 1e-10);
    assert!((interp.evaluate_derivative(10.0).unwrap() - 10.0).abs() < 1e-10);
}

/// Test evaluate_derivative.
#[test]
fn test_evaluate_derivative() {
    let x = [0.0, 1.0, 2.0, 3.0];
    let y = [0.0, 3.0, 6.0, 9.0];
    let interp = PchipInterpolator::try_new(&x, &y).unwrap();

    // For linear data with slope 3.0, the derivative should be 3.0 everywhere.
    assert!((interp.evaluate_derivative(0.0).unwrap() - 3.0).abs() < 1e-10);
    assert!((interp.evaluate_derivative(0.5).unwrap() - 3.0).abs() < 1e-10);
    assert!((interp.evaluate_derivative(1.5).unwrap() - 3.0).abs() < 1e-10);
    assert!((interp.evaluate_derivative(3.0).unwrap() - 3.0).abs() < 1e-10);
    assert!(interp.evaluate_derivative(-0.1).is_none());
    assert!(interp.evaluate_derivative(3.1).is_none());
}
