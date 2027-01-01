//! Regression tests for the BTC-USDC paper-run findings.

use super::test_support::Harness;
use super::*;
use std::fs;

#[tokio::test]
async fn ema_cross_strategy_emits_only_on_the_cross_not_every_candle() {
    // Arrange: exercise the checked-in strategy over a sustained bullish regime.
    let path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../strategien/ema_cross_20_50.omni");
    let script = fs::read_to_string(path).expect("EMA-cross strategy");
    let h = Harness::new("ema-cross-edge", &script);
    let closes = [vec![100.0; 100], vec![120.0; 100]].concat();

    // Act
    h.run(&closes, Some(1000.0), Network::Testnet, 0.001)
        .await
        .expect("run");

    // Assert: one buy at the crossover, not one buy on every later candle.
    let placed = h.placed.lock().expect("placed");
    assert_eq!(placed.len(), 1);
    assert_eq!(placed[0].side, Side::Buy);
}

#[test]
fn long_only_sell_quantity_is_capped_at_the_run_owned_spot_balance() {
    // Arrange: the buy fee left 0.00019792008 BTC from a 0.0002 BTC order.
    let mut guard = LongOnlyGuard::new().resume_owned(Some(0.00019792008));

    // Act
    let sell_quantity = guard.sellable_quantity(0.0002, 0.00019792008);

    // Assert: the run can sell its full remaining amount, but never more.
    assert!((sell_quantity - 0.00019792008).abs() < 1e-12);
}

#[tokio::test]
async fn guarded_spot_sell_uses_the_clamped_run_owned_quantity() {
    // Arrange: only 0.00019792008 BTC remains after the base-currency fee.
    let mut trading = super::test_support::trading_with(1000.0, 0.00019792008);
    trading.is_perpetual = false;
    let request = OrderRequest::market("BTC-USDC".into(), Side::Sell, 0.0002);
    let mut risk = omnitrade_risk::guard::RiskGuard::testnet();
    let mut exposure = ExposureLimit::new(25.0).resume_owned(Some(0.00019792008));
    let mut long_only = LongOnlyGuard::new().resume_owned(Some(0.00019792008));

    // Act
    let result = place_order_guarded(
        &trading,
        &mut risk,
        &request,
        63_600.0,
        1000.0,
        None,
        Some(&mut exposure),
        Some(&mut long_only),
    )
    .await;

    // Assert
    assert!(result.is_ok(), "{result:?}");
    let placed = trading.placed.lock().expect("placed");
    assert_eq!(placed.len(), 1);
    assert!((placed[0].quantity - 0.00019792008).abs() < 1e-12);
}
