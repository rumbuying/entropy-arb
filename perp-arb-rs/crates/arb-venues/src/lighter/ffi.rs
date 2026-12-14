use anyhow::{anyhow, Result};
use libloading::{Library, Symbol};
use parking_lot::Mutex;
use std::ffi::{c_char, c_int, c_longlong, c_void, CStr, CString};
use std::path::Path;
use std::sync::mpsc as std_mpsc;
use tokio::sync::oneshot;

/// Process-wide CGO serialization guard so simultaneous Lighter-RH (chain 466324)
/// and Lighter-Mainnet (chain 304) signer threads share the Go `.so` runtime safely.
static CGO_LOCK: Mutex<()> = Mutex::new(());

/// Exact C ABI structs from `lighter-signer-linux-amd64.h`.
#[repr(C)]
struct StrOrErr {
    str_ptr: *mut c_char,
    err_ptr: *mut c_char,
}

#[repr(C)]
struct SignedTxResponse {
    tx_type: u8,
    tx_info: *mut c_char,
    tx_hash: *mut c_char,
    message_to_sign: *mut c_char,
    err: *mut c_char,
}

type FnCreateClient = unsafe extern "C" fn(*mut c_char, *mut c_char, c_int, c_int, c_longlong) -> *mut c_char;
type FnCheckClient = unsafe extern "C" fn(c_int, c_longlong) -> *mut c_char;
type FnCreateAuthToken = unsafe extern "C" fn(c_longlong, c_int, c_longlong) -> StrOrErr;
type FnSignCreateOrder = unsafe extern "C" fn(
    c_longlong,  // market_index (v1.0.16 supports int64 up to 2^48 - 1, incl. 4095+)
    c_longlong,  // client_order_index
    c_longlong,  // base_amount
    c_int,       // price
    c_int,       // is_ask
    c_int,       // order_type
    c_int,       // time_in_force
    c_int,       // reduce_only
    c_int,       // trigger_price
    c_longlong,  // order_expiry
    c_longlong,  // integrator_account_index
    c_int,       // integrator_taker_fee
    c_int,       // integrator_maker_fee
    u8,          // self_trade_behavior_mode
    u8,          // self_trade_equality_mode
    u8,          // skip_nonce
    c_longlong,  // nonce
    c_int,       // api_key_index
    c_longlong,  // account_index
) -> SignedTxResponse;
type FnSignCancelAllOrders = unsafe extern "C" fn(
    c_int,       // time_in_force
    c_longlong,  // time
    c_longlong,  // cancel_all_market_index
    u8,          // skip_nonce
    c_longlong,  // nonce
    c_int,       // api_key_index
    c_longlong,  // account_index
) -> SignedTxResponse;
type FnFree = unsafe extern "C" fn(*mut c_void);

#[derive(Debug, Clone)]
pub struct LighterSignedTx {
    pub tx_type: u8,
    pub tx_info: String,
    pub tx_hash: String,
}

pub struct SignOrderParams {
    pub market_index: i64,
    pub client_order_index: i64,
    pub base_amount: i64,
    pub price: i32,
    pub is_ask: bool,
    pub order_type: i32,
    pub time_in_force: i32,
    pub reduce_only: bool,
    pub order_expiry: i64,
    pub nonce: i64,
}

enum SignerCmd {
    AuthToken {
        deadline_sec: i64,
        reply: oneshot::Sender<Result<String>>,
    },
    SignCreateOrder {
        params: SignOrderParams,
        reply: oneshot::Sender<Result<LighterSignedTx>>,
    },
    SignCancelAll {
        market_index: i64,
        nonce: i64,
        reply: oneshot::Sender<Result<LighterSignedTx>>,
    },
}

/// Thread-safe handle to Lighter's Go CGO signer shared library.
/// All FFI calls run sequentially on a single dedicated OS thread to eliminate any CGO race
/// and guarantee every returned C string is freed via `Free(ptr)`.
pub struct LighterFfiSigner {
    tx: std_mpsc::Sender<SignerCmd>,
    pub account_index: i64,
    pub api_key_index: i32,
}

impl LighterFfiSigner {
    pub fn spawn(
        so_path: &Path,
        api_url: &str,
        private_key_hex: &str,
        chain_id: i32,
        api_key_index: i32,
        account_index: i64,
        verify_online: bool,
    ) -> Result<Self> {
        let so_path = so_path.to_path_buf();
        let api_url = api_url.to_string();
        let private_key_hex = private_key_hex.trim().to_string();
        let (cmd_tx, cmd_rx) = std_mpsc::channel::<SignerCmd>();
        let (init_tx, init_rx) = std_mpsc::sync_channel::<Result<()>>(1);

        std::thread::Builder::new()
            .name("lighter-ffi-signer".into())
            .spawn(move || {
                let init_res = (|| -> Result<Library> {
                    unsafe {
                        let lib = Library::new(&so_path)
                            .map_err(|e| anyhow!("load lighter .so {:?}: {}", so_path, e))?;
                        let f_create: Symbol<FnCreateClient> = lib.get(b"CreateClient")?;
                        let f_check: Symbol<FnCheckClient> = lib.get(b"CheckClient")?;
                        let f_free: Symbol<FnFree> = lib.get(b"Free")?;

                        let c_url = CString::new(api_url)?;
                        let c_pk = CString::new(private_key_hex)?;
                        let _g = CGO_LOCK.lock();
                        let err_ptr = f_create(
                            c_url.as_ptr() as *mut c_char,
                            c_pk.as_ptr() as *mut c_char,
                            chain_id,
                            api_key_index,
                            account_index,
                        );
                        if let Some(err) = take_c_string(err_ptr, *f_free) {
                            return Err(anyhow!("Lighter CreateClient failed: {err}"));
                        }
                        if verify_online {
                            let chk_ptr = f_check(api_key_index, account_index);
                            if let Some(err) = take_c_string(chk_ptr, *f_free) {
                                return Err(anyhow!("Lighter CheckClient failed: {err}"));
                            }
                        }
                        drop(_g);
                        Ok(lib)
                    }
                })();

                let lib = match init_res {
                    Ok(lib) => {
                        let _ = init_tx.send(Ok(()));
                        lib
                    }
                    Err(e) => {
                        let _ = init_tx.send(Err(e));
                        return;
                    }
                };

                unsafe {
                    let f_auth: FnCreateAuthToken = *lib.get::<FnCreateAuthToken>(b"CreateAuthToken").expect("CreateAuthToken");
                    let f_order: FnSignCreateOrder = *lib.get::<FnSignCreateOrder>(b"SignCreateOrder").expect("SignCreateOrder");
                    let f_cancel_all: FnSignCancelAllOrders = *lib.get::<FnSignCancelAllOrders>(b"SignCancelAllOrders").expect("SignCancelAllOrders");
                    let f_free: FnFree = *lib.get::<FnFree>(b"Free").expect("Free");

                    while let Ok(cmd) = cmd_rx.recv() {
                        match cmd {
                            SignerCmd::AuthToken { deadline_sec, reply } => {
                                let _g = CGO_LOCK.lock();
                                let res = f_auth(deadline_sec, api_key_index, account_index);
                                let s = take_c_string(res.str_ptr, f_free);
                                let err = take_c_string(res.err_ptr, f_free);
                                drop(_g);
                                let out = match (s, err) {
                                    (_, Some(e)) if !e.is_empty() => Err(anyhow!("CreateAuthToken: {e}")),
                                    (Some(tok), _) => Ok(tok),
                                    _ => Err(anyhow!("CreateAuthToken returned null")),
                                };
                                let _ = reply.send(out);
                            }
                            SignerCmd::SignCreateOrder { params, reply } => {
                                let _g = CGO_LOCK.lock();
                                let res = f_order(
                                    params.market_index,
                                    params.client_order_index,
                                    params.base_amount,
                                    params.price,
                                    if params.is_ask { 1 } else { 0 },
                                    params.order_type,
                                    params.time_in_force,
                                    if params.reduce_only { 1 } else { 0 },
                                    0, // trigger_price = NIL_TRIGGER_PRICE
                                    params.order_expiry,
                                    0, // integrator_account_index
                                    0, // integrator_taker_fee
                                    0, // integrator_maker_fee
                                    0, // self_trade_behavior_mode
                                    0, // self_trade_equality_mode
                                    0, // skip_nonce = OFF
                                    params.nonce,
                                    api_key_index,
                                    account_index,
                                );
                                let out = decode_signed_tx(res, f_free);
                                drop(_g);
                                let _ = reply.send(out);
                            }
                            SignerCmd::SignCancelAll { market_index, nonce, reply } => {
                                // Immediate cancel-all: time_in_force=0 (IMMEDIATE), time=0
                                let _g = CGO_LOCK.lock();
                                let res = f_cancel_all(
                                    0,
                                    0,
                                    market_index,
                                    0,
                                    nonce,
                                    api_key_index,
                                    account_index,
                                );
                                let out = decode_signed_tx(res, f_free);
                                drop(_g);
                                let _ = reply.send(out);
                            }
                        }
                    }
                }
            })?;

        init_rx
            .recv()
            .map_err(|_| anyhow!("lighter signer thread exited during init"))??;

        Ok(Self {
            tx: cmd_tx,
            account_index,
            api_key_index,
        })
    }

    pub async fn create_auth_token(&self, ttl_sec: i64) -> Result<String> {
        let deadline = chrono::Utc::now().timestamp() + ttl_sec;
        let (tx, rx) = oneshot::channel();
        self.tx
            .send(SignerCmd::AuthToken {
                deadline_sec: deadline,
                reply: tx,
            })
            .map_err(|_| anyhow!("signer thread stopped"))?;
        rx.await.map_err(|_| anyhow!("signer reply dropped"))?
    }

    pub async fn sign_create_order(&self, params: SignOrderParams) -> Result<LighterSignedTx> {
        let (tx, rx) = oneshot::channel();
        self.tx
            .send(SignerCmd::SignCreateOrder { params, reply: tx })
            .map_err(|_| anyhow!("signer thread stopped"))?;
        rx.await.map_err(|_| anyhow!("signer reply dropped"))?
    }

    pub async fn sign_cancel_all(&self, market_index: i64, nonce: i64) -> Result<LighterSignedTx> {
        let (tx, rx) = oneshot::channel();
        self.tx
            .send(SignerCmd::SignCancelAll {
                market_index,
                nonce,
                reply: tx,
            })
            .map_err(|_| anyhow!("signer thread stopped"))?;
        rx.await.map_err(|_| anyhow!("signer reply dropped"))?
    }
}

unsafe fn take_c_string(ptr: *mut c_char, f_free: FnFree) -> Option<String> {
    if ptr.is_null() {
        return None;
    }
    let s = CStr::from_ptr(ptr).to_string_lossy().into_owned();
    f_free(ptr as *mut c_void);
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
}

unsafe fn decode_signed_tx(res: SignedTxResponse, f_free: FnFree) -> Result<LighterSignedTx> {
    let tx_info = take_c_string(res.tx_info, f_free);
    let tx_hash = take_c_string(res.tx_hash, f_free);
    let _msg = take_c_string(res.message_to_sign, f_free);
    let err = take_c_string(res.err, f_free);
    if let Some(e) = err {
        return Err(anyhow!("Lighter sign error: {e}"));
    }
    Ok(LighterSignedTx {
        tx_type: res.tx_type,
        tx_info: tx_info.ok_or_else(|| anyhow!("null txInfo from Lighter signer"))?,
        tx_hash: tx_hash.unwrap_or_default(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[tokio::test]
    async fn test_lighter_so_loads_and_signs_without_leak() {
        // Locate vendored .so relative to crate root
        let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let so_path = manifest_dir.join("../../vendor/lighter/lighter-signer-linux-amd64.so");
        if !so_path.exists() {
            return;
        }
        // Dummy 40-byte (80 hex) key for offline local signing smoke check
        let dummy_key = "11".repeat(40);
        let signer = LighterFfiSigner::spawn(
            &so_path,
            "https://api.rh.lighter.xyz",
            &dummy_key,
            466324,
            2,
            12345,
            false,
        )
        .expect("CreateClient must succeed offline");

        let tok = signer.create_auth_token(600).await.expect("CreateAuthToken");
        assert!(!tok.is_empty());

        // Verify extended market_id >= 4095 (e.g. XMR=4098, AAVE=4097, SNDK=4110) signs cleanly!
        let ext = signer
            .sign_create_order(SignOrderParams {
                market_index: 4098,
                client_order_index: 9001,
                base_amount: 500,
                price: 33400,
                is_ask: false,
                order_type: 1,
                time_in_force: 0,
                reduce_only: false,
                order_expiry: 0,
                nonce: 99,
            })
            .await
            .expect("SignCreateOrder extended market_index=4098");
        assert!(ext.tx_info.contains("\"MarketIndex\":4098"), "got {}", ext.tx_info);

        for i in 0..50 {
            let signed = signer
                .sign_create_order(SignOrderParams {
                    market_index: 1,
                    client_order_index: 1000 + i,
                    base_amount: 1000,
                    price: 50000,
                    is_ask: false,
                    order_type: 1,
                    time_in_force: 0,
                    reduce_only: false,
                    order_expiry: 0,
                    nonce: 10 + i,
                })
                .await
                .expect("SignCreateOrder");
            assert!(signed.tx_info.starts_with('{'));
            assert!(signed.tx_type > 0);
        }
    }
}
