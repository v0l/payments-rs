use crate::lightning::{
    AddInvoiceRequest, AddInvoiceResponse, InvoiceUpdate, LightningNode, PayInvoiceRequest,
    PayInvoiceResponse,
};
use anyhow::{Result, anyhow};
use async_trait::async_trait;
use fedimint_tonic_lnd::invoicesrpc::lookup_invoice_msg::InvoiceRef;
use fedimint_tonic_lnd::invoicesrpc::{CancelInvoiceMsg, LookupInvoiceMsg};
use fedimint_tonic_lnd::lnrpc::invoice::InvoiceState;
use fedimint_tonic_lnd::lnrpc::{Invoice, InvoiceSubscription};
use fedimint_tonic_lnd::routerrpc::SendPaymentRequest;
pub use fedimint_tonic_lnd::setup_crypto_provider;
use fedimint_tonic_lnd::{Client, connect};
use futures::{Stream, StreamExt};
use std::path::Path;
use std::pin::Pin;

#[derive(Clone)]
pub struct LndNode {
    client: Client,
}

impl LndNode {
    pub async fn new(url: &str, cert: &Path, macaroon: &Path) -> Result<Self> {
        let lnd = connect(
            url.to_string(),
            cert.to_str().unwrap(),
            macaroon.to_str().unwrap(),
        )
        .await
        .map_err(|e| anyhow!("Failed to connect to LND: {}", e.to_string()))?;

        Ok(Self { client: lnd })
    }

    pub fn client(&self) -> Client {
        self.client.clone()
    }
}

#[async_trait]
impl LightningNode for LndNode {
    async fn add_invoice(&self, req: AddInvoiceRequest) -> Result<AddInvoiceResponse> {
        let mut client = self.client.clone();
        let ln = client.lightning();
        let res = ln
            .add_invoice(Invoice {
                memo: req.memo.unwrap_or_default(),
                value_msat: req.amount as i64,
                expiry: req.expire.unwrap_or(3600) as i64,
                ..Default::default()
            })
            .await?;

        let inner = res.into_inner();
        Ok(AddInvoiceResponse::from_invoice(
            &inner.payment_request,
            None,
        )?)
    }

    async fn cancel_invoice(&self, id: &Vec<u8>) -> Result<()> {
        let mut client = self.client.clone();
        let ln = client.invoices();
        ln.cancel_invoice(CancelInvoiceMsg {
            payment_hash: id.clone().into(),
        })
        .await?;
        Ok(())
    }

    async fn pay_invoice(&self, req: PayInvoiceRequest) -> Result<PayInvoiceResponse> {
        let mut client = self.client.clone();
        let router = client.router();
        let mut stream = router
            .send_payment_v2(SendPaymentRequest {
                payment_request: req.invoice.clone(),
                timeout_seconds: req.timeout_seconds.unwrap_or(60) as i32,
                ..Default::default()
            })
            .await?
            .into_inner();

        // Wait for the final payment result
        let mut final_result = None;
        while let Some(update) = stream.message().await? {
            // LND sends multiple updates, we want the final one
            final_result = Some(update);
        }

        let payment = final_result.ok_or_else(|| anyhow!("No payment result received"))?;
        
        if payment.status != 2 {
            // 2 = SUCCEEDED
            let failure_reason = if !payment.failure_reason().as_str_name().is_empty() {
                payment.failure_reason().as_str_name()
            } else {
                "Unknown failure"
            };
            return Err(anyhow!("Payment failed: {}", failure_reason));
        }

        Ok(PayInvoiceResponse {
            payment_hash: hex::encode(&payment.payment_hash),
            payment_preimage: Some(hex::encode(&payment.payment_preimage)),
            amount_msat: payment.value_msat as u64,
            fee_msat: payment.fee_msat as u64,
        })
    }

    async fn subscribe_invoices(
        &self,
        from_payment_hash: Option<Vec<u8>>,
    ) -> Result<Pin<Box<dyn Stream<Item = InvoiceUpdate> + Send>>> {
        let mut client = self.client.clone();
        let from_settle_index = if let Some(ph) = from_payment_hash {
            if let Ok(inv) = client
                .invoices()
                .lookup_invoice_v2(LookupInvoiceMsg {
                    lookup_modifier: 0,
                    invoice_ref: Some(InvoiceRef::PaymentHash(ph)),
                })
                .await
            {
                inv.into_inner().settle_index
            } else {
                0
            }
        } else {
            0
        };

        let stream = client
            .lightning()
            .subscribe_invoices(InvoiceSubscription {
                add_index: 0,
                settle_index: from_settle_index,
            })
            .await?;

        let stream = stream.into_inner();
        Ok(Box::pin(stream.map(|i| match i {
            Ok(m) => invoice_update(m),
            Err(e) => InvoiceUpdate::Error(e.to_string()),
        })))
    }

    async fn lookup_invoice(&self, payment_hash: &[u8]) -> Result<InvoiceUpdate> {
        let mut client = self.client.clone();
        let inv = client
            .invoices()
            .lookup_invoice_v2(LookupInvoiceMsg {
                lookup_modifier: 0,
                invoice_ref: Some(InvoiceRef::PaymentHash(payment_hash.to_vec())),
            })
            .await?;
        Ok(invoice_update(inv.into_inner()))
    }
}

fn invoice_update(m: Invoice) -> InvoiceUpdate {
    const SETTLED: i32 = InvoiceState::Settled as i32;
    const CREATED: i32 = InvoiceState::Open as i32;
    const CANCELED: i32 = InvoiceState::Canceled as i32;
    let payment_hash = hex::encode(m.r_hash);
    match m.state {
        SETTLED => InvoiceUpdate::Settled {
            payment_hash,
            preimage: Some(hex::encode(m.r_preimage)),
            external_id: None,
            settle_index: (m.settle_index != 0).then_some(m.settle_index),
        },
        CREATED => InvoiceUpdate::Created {
            payment_hash,
            payment_request: m.payment_request,
        },
        CANCELED => InvoiceUpdate::Canceled { payment_hash },
        _ => InvoiceUpdate::Unknown { payment_hash },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settled(settle_index: u64) -> Invoice {
        Invoice {
            r_hash: vec![1u8; 32],
            r_preimage: vec![2u8; 32],
            state: InvoiceState::Settled as i32,
            settle_index,
            ..Default::default()
        }
    }

    #[test]
    fn settled_invoice_carries_settle_index() {
        match invoice_update(settled(42)) {
            InvoiceUpdate::Settled {
                payment_hash,
                preimage,
                settle_index,
                ..
            } => {
                assert_eq!(payment_hash, hex::encode([1u8; 32]));
                assert_eq!(preimage, Some(hex::encode([2u8; 32])));
                assert_eq!(settle_index, Some(42));
            }
            u => panic!("unexpected {:?}", u),
        }
    }

    #[test]
    fn zero_settle_index_is_unset() {
        match invoice_update(settled(0)) {
            InvoiceUpdate::Settled { settle_index, .. } => assert_eq!(settle_index, None),
            u => panic!("unexpected {:?}", u),
        }
    }

    #[test]
    fn open_and_canceled_invoices_map_to_their_state() {
        let open = Invoice {
            state: InvoiceState::Open as i32,
            payment_request: "lnbc1".to_string(),
            ..Default::default()
        };
        assert!(matches!(
            invoice_update(open),
            InvoiceUpdate::Created { payment_request, .. } if payment_request == "lnbc1"
        ));
        let canceled = Invoice {
            state: InvoiceState::Canceled as i32,
            ..Default::default()
        };
        assert!(matches!(
            invoice_update(canceled),
            InvoiceUpdate::Canceled { .. }
        ));
        let accepted = Invoice {
            state: InvoiceState::Accepted as i32,
            ..Default::default()
        };
        assert!(matches!(
            invoice_update(accepted),
            InvoiceUpdate::Unknown { .. }
        ));
    }
}
