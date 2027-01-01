use super::*;
use serde_json::json;

fn btc_swap() -> Instrument {
    Instrument::parse(&json!({
        "instId": "BTC-USDT-SWAP", "instType": "SWAP", "ctVal": "0.01",
        "ctValCcy": "BTC", "lotSz": "0.01", "minSz": "0.01",
    }))
    .expect("fixture parses")
}

fn btc_spot() -> Instrument {
    Instrument::parse(&json!({
        "instId": "BTC-USDC", "instType": "SPOT", "lotSz": "0.00000001", "minSz": "0.00001",
    }))
    .expect("fixture parses")
}

fn sol_xperp() -> Instrument {
    // Gemessen an eea.okx.com: ctVal in der Base (ctValCcy=SOL).
    Instrument::parse(&json!({
        "instId": "SOL-USD_UM_XPERP-310404", "instType": "FUTURES", "ctVal": "0.01",
        "ctValCcy": "SOL", "lotSz": "1", "minSz": "1",
    }))
    .expect("fixture parses")
}

fn seeded_client(inst: &Instrument) -> OkxRestClient {
    use crate::{ApiCredentials, Network};
    let creds = ApiCredentials::new("key".to_string(), "secret".to_string(), Network::Testnet);
    let client = OkxRestClient::new(creds, "passphrase".to_string()).expect("client");
    client
        .instruments
        .write()
        .expect("lock")
        .insert(inst.inst_id.clone(), inst.clone());
    client
}

#[tokio::test]
async fn spot_instrument_returns_cached_spot_rules() {
    let client = seeded_client(&btc_spot());
    let inst = client
        .spot_instrument("BTC-USDC")
        .await
        .expect("cached spot rules");
    assert_eq!(inst.lot_sz, 0.00000001);
    assert_eq!(inst.min_sz, 0.00001);
}

#[tokio::test]
async fn spot_instrument_rejects_cached_contract_rules() {
    let client = seeded_client(&btc_swap());
    assert!(matches!(
        client.spot_instrument("BTC-USDT-SWAP").await,
        Err(ExchangeError::InvalidRequest(_))
    ));
}

#[test]
fn rejects_loaded_instrument_with_unexpected_type() {
    assert!(matches!(
        validate_loaded_instrument(btc_swap(), InstType::Spot),
        Err(ExchangeError::InvalidRequest(_))
    ));
}

#[test]
fn long_position_converts_contracts_and_carries_upl() {
    // Arrange: 5 Kontrakte long, Verlust -12.5 USDT
    let data =
        [json!({"instId": "BTC-USDT-SWAP", "pos": "5", "upl": "-12.5", "liqPx": "", "markPx": ""})];
    // Act
    let snap = parse_swap_position(&data, &btc_swap()).expect("parses");
    // Assert
    assert!(snap.is_perpetual);
    assert!((snap.base_qty - 0.05).abs() < 1e-12);
    assert!((snap.unrealized_pnl + 12.5).abs() < 1e-12);
}

#[test]
fn short_position_is_negative_in_base() {
    let data =
        [json!({"instId": "BTC-USDT-SWAP", "pos": "-3", "upl": "4", "liqPx": "", "markPx": ""})];
    let snap = parse_swap_position(&data, &btc_swap()).expect("parses");
    assert!((snap.base_qty + 0.03).abs() < 1e-12);
}

#[test]
fn xperp_order_body_converts_base_to_contracts() {
    // Regression: Vor 21.10.2026 nahm der XPERP-Zweig quantity unverändert als
    // Kontrakte, während die Live-Schleife quantity × Kurs als Base-Notional
    // rechnete (Einheitsmismatch: 19 × 106 = 2014 statt 20 USDC). Seitdem ist
    // quantity für XPERP wie für SWAP die Base-Währung.
    use omnitrade_core::Side;
    let client = seeded_client(&sol_xperp());
    // 0.19 SOL / ctVal 0.01 SOL = 19 Kontrakte
    let (body, _) = client
        .swap_order_body(
            &OrderRequest::market("SOL-USD_UM_XPERP-310404".into(), Side::Buy, 0.19),
            None,
        )
        .expect("order body");
    assert_eq!(body["sz"], "19");
    assert_eq!(body["tdMode"], "isolated");
    assert_eq!(body["side"], "buy");
    // SWAP bleibt unverändert: 0.05 BTC / ctVal 0.01 = 5 Kontrakte
    let client = seeded_client(&btc_swap());
    let (body, _) = client
        .swap_order_body(
            &OrderRequest::market("BTC-USDT-SWAP".into(), Side::Buy, 0.05),
            None,
        )
        .expect("order body");
    assert_eq!(body["sz"], "5.00");
}

#[test]
fn swap_order_body_reports_floored_base_quantity() {
    use omnitrade_core::Side;
    let client = seeded_client(&btc_swap());
    let (_, quantity) = client
        .swap_order_body(
            &OrderRequest::market("BTC-USDT-SWAP".into(), Side::Buy, 0.014999),
            None,
        )
        .expect("valid order");
    assert!((quantity - 0.0149).abs() < 1e-15);
}

#[test]
fn xperp_order_body_below_min_size_fails_closed() {
    use omnitrade_core::Side;
    let client = seeded_client(&sol_xperp());
    // 0.004 SOL / 0.01 = 0 Kontrakte (floor) < minSz 1
    let err = client
        .swap_order_body(
            &OrderRequest::market("SOL-USD_UM_XPERP-310404".into(), Side::Buy, 0.004),
            None,
        )
        .expect_err("unter minSz muss fehlschlagen");
    assert!(err.to_string().contains("Minimum"), "{err}");
}

#[test]
fn empty_result_means_flat_perpetual() {
    let snap = parse_swap_position(&[], &btc_swap()).expect("parses");
    assert!(snap.is_perpetual);
    assert_eq!(snap.base_qty, 0.0);
    assert_eq!(snap.unrealized_pnl, 0.0);
}

#[test]
fn empty_text_counts_as_zero_but_missing_field_fails_closed() {
    let flat = [json!({"instId": "BTC-USDT-SWAP", "pos": "0", "upl": ""})];
    assert_eq!(
        parse_swap_position(&flat, &btc_swap())
            .expect("empty is zero")
            .unrealized_pnl,
        0.0
    );
    let missing = [json!({"instId": "BTC-USDT-SWAP", "pos": "1"})];
    assert!(parse_swap_position(&missing, &btc_swap()).is_err());
}

#[test]
fn open_position_carries_mark_and_liquidation_price() {
    let data = [json!({
        "instId": "BTC-USDT-SWAP", "pos": "2", "upl": "1.0",
        "liqPx": "45000.5", "markPx": "50000"
    })];
    let snap = parse_swap_position(&data, &btc_swap()).expect("parses");
    assert_eq!(snap.liq_price, Some(45_000.5));
    assert_eq!(snap.mark_price, Some(50_000.0));
}

/// OKX meldet `liqPx: "0"`, wenn es keine Liquidation gibt (1x isolated).
/// Das ist ein PREIS (0), kein fehlender Wert - sonst verweigert der
/// RiskGuard jedes Nachlegen (Befund 21.10.2026).
#[test]
fn liquidation_preis_null_bedeutet_keine_liquidation() {
    let data = [json!({
        "instId": "SOL-USD_UM_XPERP-310404", "pos": "10", "upl": "-0.003",
        "liqPx": "0", "markPx": "108.27"
    })];
    let inst = Instrument::parse(&json!({
        "instId": "SOL-USD_UM_XPERP-310404", "instType": "FUTURES", "ctVal": "0.01",
        "ctValCcy": "SOL", "settleCcy": "USD", "lotSz": "1", "minSz": "1",
    }))
    .expect("XPERP");
    let snap = parse_swap_position(&data, &inst).expect("parses");
    assert_eq!(
        snap.liq_price,
        Some(0.0),
        "0 ist ein Preis, kein fehlender Wert"
    );
    assert_eq!(snap.mark_price, Some(108.27));
}

#[test]
fn flat_position_has_no_liquidation_price() {
    let data = [json!({
        "instId": "BTC-USDT-SWAP", "pos": "0", "upl": "", "liqPx": "", "markPx": ""
    })];
    let snap = parse_swap_position(&data, &btc_swap()).expect("parses");
    assert_eq!(snap.liq_price, None);
    assert_eq!(snap.mark_price, None);
}

#[test]
fn contract_id_recognizes_swap_and_xperp() {
    assert!(is_contract_id("BTC-USDT-SWAP"));
    assert!(is_contract_id("BTC-USD_UM_XPERP-310404"));
    assert!(is_contract_id("btc-usd_um_xperp-310404"));
    assert!(!is_contract_id("BTC-USDT"));
    assert!(!is_contract_id("BTC-USDC"));
}

/// Optionaler Netzwerk-Smoke-Test für öffentliche lineare Instrumentmetadaten.
/// Nur manuell mit `--ignored` und `OKX_REST_BASE` ausführen; keine Konten-/Orderschnittstelle.
#[test]
#[ignore = "erfordert explizite Netzwerkfreigabe und OKX_REST_BASE"]
fn public_linear_swap_load_instrument() {
    use crate::{ApiCredentials, Network, OkxRestClient};
    let base = std::env::var("OKX_REST_BASE").ok();
    let Some(base) = base else {
        eprintln!("OKX_REST_BASE fehlt, Test übersprungen");
        return;
    };
    let creds = ApiCredentials::new(
        "public-metadata-test".to_string(),
        "public-metadata-test".to_string(),
        Network::Testnet,
    );
    let mut client = OkxRestClient::new(creds, "public-metadata-test".to_string()).expect("client");
    client = client.with_base_url(base);
    let inst = tokio_test::block_on(client.load_instrument("BTC-USDT-SWAP", InstType::Swap))
        .expect("load_instrument");
    assert_eq!(inst.inst_type, InstType::Swap);
    assert!(inst.inst_type.is_contract_based());
    assert!(inst.ct_val > 0.0);
    eprintln!("OK: geladen {} ctVal={}", inst.inst_id, inst.ct_val);
}

#[test]
fn xperp_position_parses_like_swap() {
    // Arrange: 3 Kontrakte long, ctVal 0.0001 -> 0.0003 BTC
    let inst = Instrument::parse(&json!({
        "instId": "BTC-USD_UM_XPERP-310404", "instType": "FUTURES", "ctVal": "0.0001",
        "ctValCcy": "BTC", "lotSz": "1", "minSz": "1",
    }))
    .expect("fixture parses");
    let data = [json!({
        "instId": "BTC-USD_UM_XPERP-310404", "pos": "3", "upl": "1.5",
        "liqPx": "45000.5", "markPx": "50000"
    })];
    // Act
    let snap = parse_swap_position(&data, &inst).expect("parses");
    // Assert
    assert!(snap.is_perpetual);
    assert!((snap.base_qty - 0.0003).abs() < 1e-12);
    assert!((snap.unrealized_pnl - 1.5).abs() < 1e-12);
    assert_eq!(snap.liq_price, Some(45_000.5));
    assert_eq!(snap.mark_price, Some(50_000.0));
}

#[test]
fn other_instruments_are_ignored() {
    let data = [json!({"instId": "ETH-USDT-SWAP", "pos": "9", "upl": "99"})];
    let snap = parse_swap_position(&data, &btc_swap()).expect("parses");
    assert_eq!(snap.base_qty, 0.0);
}
