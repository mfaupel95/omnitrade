//! SWAP-spezifische Teile des OKX-REST-Clients: Instrumentregeln laden, Hebel setzen,
//! Positionsmodus prüfen und Mengen zwischen Basiswährung und Kontrakten umrechnen.

use std::collections::HashMap;
use std::sync::RwLock;

use omnitrade_core::Order;
use reqwest::Method;
use serde_json::Value;

use crate::error::ExchangeError;
use crate::okx::instrument::{InstType, Instrument};
use crate::okx::rest::OkxRestClient;
use crate::okx::swap;
use crate::trading::{OrderRequest, PositionSnapshot};

/// Wertet die Antwort von `/account/positions` für ein SWAP-Instrument aus.
///
/// Fehlt ein Feld, ist das ein Fehler: ein stilles `0` würde das Risiko-Limit
/// unbemerkt außer Kraft setzen. Ein leerer Text (OKX für „nicht zutreffend“) zählt als 0.
pub(crate) fn parse_swap_position(
    data: &[Value],
    inst: &Instrument,
) -> Result<PositionSnapshot, ExchangeError> {
    let mut snapshot = PositionSnapshot {
        is_perpetual: true,
        ..PositionSnapshot::default()
    };
    for item in data {
        if item.get("instId").and_then(Value::as_str) != Some(inst.inst_id.as_str()) {
            continue;
        }
        let contracts = optional_number(item, "pos")?;
        snapshot.base_qty += inst.contracts_to_base(contracts);
        snapshot.unrealized_pnl += optional_number(item, "upl")?;
        if contracts != 0.0 && snapshot.liq_price.is_none() {
            snapshot.liq_price = optional_price(item, "liqPx")?;
            snapshot.mark_price = optional_price(item, "markPx")?;
        }
    }
    Ok(snapshot)
}

/// Preisfeld: `None` NUR bei leerem Text (OKX: „nicht zutreffend").
///
/// `0` bleibt 0. OKX meldet `liqPx: "0"` fuer Positionen OHNE Liquidationspreis
/// (1x isolated: es kann keine Liquidation geben). Wer 0 als „unbekannt" liest,
/// macht daraus `None`, und `check_liquidation_distance` verweigert dann JEDES
/// Nachlegen - am 21.10.2026 genau so passiert (`Buy` abgelehnt mit
/// „Liquidationspreis oder Markpreis fehlt bei offener Position", obwohl der
/// Markpreis mit 108,27 vorlag). Die Distanz zu 0 ist 100 %, die Sperre greift
/// also nicht - das ist die richtige Aussage.
fn optional_price(item: &Value, key: &str) -> Result<Option<f64>, ExchangeError> {
    let raw = item
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| ExchangeError::AccountError(format!("Position ohne Feld '{key}'")))?;
    if raw.is_empty() {
        return Ok(None);
    }
    let wert = raw
        .parse::<f64>()
        .ok()
        .filter(|x| x.is_finite() && *x >= 0.0)
        .ok_or_else(|| ExchangeError::AccountError(format!("Feld '{key}' ist kein Preis")))?;
    Ok(Some(wert))
}

fn optional_number(item: &Value, key: &str) -> Result<f64, ExchangeError> {
    let raw = item
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| ExchangeError::AccountError(format!("Position ohne Feld '{key}'")))?;
    if raw.is_empty() {
        return Ok(0.0);
    }
    raw.parse::<f64>()
        .ok()
        .filter(|x| x.is_finite())
        .ok_or_else(|| ExchangeError::AccountError(format!("Feld '{key}' ist keine Zahl: '{raw}'")))
}

/// Erkennt kontraktbasierte Instrumente an der OKX-Notation:
/// SWAP (`BTC-USDT-SWAP`), XPERP (`BTC-USD_UM_XPERP-310404`) und datierte
/// Futures (`BTC-USD_UM-261030`). Die Regel steht EINMAL in
/// [`crate::okx::instrument::is_contract_id`].
#[must_use]
pub(crate) fn is_contract_id(inst_id: &str) -> bool {
    crate::okx::instrument::is_contract_id(inst_id)
}

/// Cache der Instrumentregeln, befüllt durch [`OkxRestClient::load_instrument`].
pub(crate) type InstrumentCache = RwLock<HashMap<String, Instrument>>;

fn cache_poisoned() -> ExchangeError {
    ExchangeError::ApiError("Instrument-Cache nicht verfügbar".to_string())
}

fn validate_loaded_instrument(
    inst: Instrument,
    expected: InstType,
) -> Result<Instrument, ExchangeError> {
    if inst.inst_type != expected {
        return Err(ExchangeError::InvalidRequest(format!(
            "{}: OKX returned {}, expected {}",
            inst.inst_id,
            inst.inst_type.as_api_str(),
            expected.as_api_str()
        )));
    }
    Ok(inst)
}

impl OkxRestClient {
    /// Lädt die Handelsregeln eines Instruments und merkt sie für die Umrechnung vor.
    ///
    /// # Errors
    /// `ApiError`, wenn OKX das Instrument nicht kennt oder die Regeln ungültig sind.
    pub async fn load_instrument(
        &self,
        inst_id: &str,
        inst_type: InstType,
    ) -> Result<Instrument, ExchangeError> {
        let path = format!(
            "/api/v5/public/instruments?instType={}&instId={}",
            inst_type.as_api_str(),
            urlencoding::encode(inst_id)
        );
        let data = self.call(Method::GET, &path, None).await?;
        let inst = data
            .first()
            .ok_or_else(|| ExchangeError::ApiError(format!("{inst_id}: Instrument unbekannt")))
            .and_then(Instrument::parse)?;
        let inst = validate_loaded_instrument(inst, inst_type)?;
        self.instruments
            .write()
            .map_err(|_| cache_poisoned())?
            .insert(inst.inst_id.clone(), inst.clone());
        Ok(inst)
    }

    /// Setzt den Hebel (isolated) für ein Instrument. Deckel: [`swap::MAX_LEVERAGE`].
    ///
    /// # Errors
    /// `InvalidRequest` bei Hebel außerhalb des Bereichs, sonst API-Fehler.
    pub async fn set_leverage(&self, inst_id: &str, lever: u32) -> Result<(), ExchangeError> {
        let body = swap::leverage_body(inst_id, lever)?;
        self.call(Method::POST, "/api/v5/account/set-leverage", Some(&body))
            .await
            .map(|_| ())
    }

    /// Stellt sicher, dass das Konto im one-way-Modus läuft. Fail closed.
    ///
    /// # Errors
    /// `AccountError` im Hedge-Modus, sonst API-Fehler.
    pub async fn ensure_net_mode(&self) -> Result<(), ExchangeError> {
        let data = self
            .call(Method::GET, "/api/v5/account/config", None)
            .await?;
        swap::check_position_mode(&data)
    }

    /// Abrechnungswaehrung des KONTOS (`settleCcy` aus `/account/config`).
    ///
    /// Diese Waehrung ist die Wahrheit fuer die Equity-Bewertung: bei XPERP sagt
    /// das Instrument `settleCcy: USD`, waehrend dasselbe Konto in USDC abrechnet
    /// (gemessen an eea.okx.com am 21.10.2026: acctLv 2, settleCcy USDC). Wer dem
    /// Instrument glaubt, findet im Kontostand keinen Bestand und bewertet mit 0.
    ///
    /// # Errors
    /// API-Fehler beim Lesen der Kontokonfiguration; `None`, wenn das Feld fehlt.
    pub async fn account_settle_ccy(&self) -> Result<Option<String>, ExchangeError> {
        let data = self
            .call(Method::GET, "/api/v5/account/config", None)
            .await?;
        Ok(data
            .first()
            .and_then(|v| v.get("settleCcy"))
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(str::to_string))
    }

    /// Liefert die gecachte SWAP-Regel oder einen Fehler mit Handlungsanweisung.
    pub(crate) fn swap_instrument(&self, inst_id: &str) -> Result<Instrument, ExchangeError> {
        let cached = self
            .instruments
            .read()
            .map_err(|_| cache_poisoned())?
            .get(inst_id)
            .cloned();
        cached
            .filter(|i| i.inst_type.is_contract_based())
            .ok_or_else(|| {
                ExchangeError::InvalidRequest(format!(
                    "{inst_id}: SWAP/XPERP-Instrument nicht geladen (load_instrument zuerst)"
                ))
            })
    }

    /// Liefert Spot-Regeln aus dem Cache oder lädt sie einmal öffentlich nach.
    pub(crate) async fn spot_instrument(&self, inst_id: &str) -> Result<Instrument, ExchangeError> {
        let cached = self
            .instruments
            .read()
            .map_err(|_| cache_poisoned())?
            .get(inst_id)
            .cloned();
        let inst = match cached {
            Some(inst) => inst,
            None => self.load_instrument(inst_id, InstType::Spot).await?,
        };
        if matches!(inst.inst_type, InstType::Spot) {
            Ok(inst)
        } else {
            Err(ExchangeError::InvalidRequest(format!(
                "{inst_id}: erwartetes SPOT-Instrument, Cache enthält {}",
                inst.inst_type.as_api_str()
            )))
        }
    }

    /// Baut den Order-Body für SWAP/XPERP. Die Menge wird auf Kontrakte gerundet, bevor sie
    /// den Adapter verlässt. quantity ist bei BEIDEN Instrumentklassen die Base-Währung;
    /// die Umrechnung läuft über ctVal (bei XPERP ist ctValCcy die Base, gemessen an
    /// eea.okx.com: BTC-USD_UM_XPERP-310404 ctVal=0.0001, ctValCcy=BTC). Einheitliche
    /// Semantik, damit die Live-Schleife quantity × Kurs als Notional rechnen kann.
    pub(crate) fn swap_order_body(
        &self,
        req: &OrderRequest,
        px: Option<f64>,
    ) -> Result<(Value, f64), ExchangeError> {
        let inst = self.swap_instrument(&req.symbol)?;
        let contracts = inst.base_to_contracts(req.quantity)?;
        let text = swap::format_contracts(contracts, inst.lot_sz);
        Ok((
            swap::order_body(req, &text, px),
            inst.contracts_to_base(contracts),
        ))
    }

    /// Liest die Position eines SWAP-Instruments (`/account/positions`).
    pub(crate) async fn fetch_swap_position(
        &self,
        inst_id: &str,
    ) -> Result<PositionSnapshot, ExchangeError> {
        let inst = self.swap_instrument(inst_id)?;
        let path = format!(
            "/api/v5/account/positions?instType={}&instId={}",
            inst.inst_type.as_api_str(),
            urlencoding::encode(inst_id)
        );
        let data = self.call(Method::GET, &path, None).await?;
        parse_swap_position(&data, &inst)
    }

    /// Rechnet Kontraktmengen einer SWAP-Order in Basiswährung zurück. SPOT bleibt unberührt.
    pub(crate) fn to_base_units(&self, mut order: Order) -> Result<Order, ExchangeError> {
        if !is_contract_id(&order.symbol) {
            return Ok(order);
        }
        let inst = self.swap_instrument(&order.symbol)?;
        order.quantity = inst.contracts_to_base(order.quantity);
        order.filled_quantity = inst.contracts_to_base(order.filled_quantity);
        Ok(order)
    }
}

#[cfg(test)]
mod tests;
