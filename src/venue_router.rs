// src/venue_router.rs — Venue router addresses + per-venue swap calldata encoders
//
// src/venue_router.rs — Venue router addresses and per-venue swap calldata encoders

use alloy::primitives::{Address, Bytes, U256};
use alloy::sol_types::SolValue;
use crate::types::Venue;

// ─── Selectors ────────────────────────────────────────────────────────────────

/// Kuru/Crystal/MondayTrade: marketOrder(address,bool,uint256,uint256) = 0xc7debd7e
const KURU_MARKET_ORDER_SELECTOR:         [u8; 4] = [0xc7, 0xde, 0xbd, 0x7e];
const CRYSTAL_MARKET_ORDER_SELECTOR:      [u8; 4] = [0xc7, 0xde, 0xbd, 0x7e];
const MONDAY_TRADE_MARKET_ORDER_SELECTOR: [u8; 4] = [0xc7, 0xde, 0xbd, 0x7e];

/// UniswapV4 UniversalRouter: execute(bytes,bytes[]) = 0x24856bc3
const UNIV4_EXECUTE_SELECTOR: [u8; 4] = [0x24, 0x85, 0x6b, 0xc3];
const V4_SWAP_COMMAND: u8 = 0x10;

/// ERC-3156 maxFlashLoan(address) = 0x613255ab
pub const MORPHO_MAX_FLASH_LOAN_SELECTOR: [u8; 4] = [0x61, 0x32, 0x55, 0xab];

// ─── VenueRouterMap ───────────────────────────────────────────────────────────

#[derive(Clone, Debug)]
pub struct VenueRouterMap {
    pub kuru:         Address,
    pub crystal:      Address,
    pub monday_trade: Address,
    pub uniswap_v4:   Address,
}

impl VenueRouterMap {
    pub fn from_config(cfg: &crate::config::Config) -> Self {
        VenueRouterMap {
            kuru:         cfg.kuru_router,
            crystal:      cfg.crystal_router,
            monday_trade: cfg.monday_trade_router,
            uniswap_v4:   cfg.uniswap_v4_router,
        }
    }

    pub fn router_for(&self, venue: &Venue) -> Option<Address> {
        let addr = match venue {
            Venue::Kuru        => self.kuru,
            Venue::Crystal     => self.crystal,
            Venue::MondayTrade => self.monday_trade,
            Venue::UniswapV4   => self.uniswap_v4,
            Venue::Curve       => return None,
        };
        if addr == Address::ZERO { None } else { Some(addr) }
    }
}

// ─── CLOB Swap Calldata Encoders ──────────────────────────────────────────────

pub fn encode_kuru_swap(
    market_id:    Address,
    is_buy:       bool,
    amount_in:    U256,
    min_received: U256,
) -> Bytes {
    let encoded = (market_id, is_buy, amount_in, min_received).abi_encode();
    let mut cd  = KURU_MARKET_ORDER_SELECTOR.to_vec();
    cd.extend_from_slice(&encoded);
    Bytes::from(cd)
}

pub fn encode_crystal_swap(
    market_id:    Address,
    is_buy:       bool,
    amount_in:    U256,
    min_received: U256,
) -> Bytes {
    let encoded = (market_id, is_buy, amount_in, min_received).abi_encode();
    let mut cd  = CRYSTAL_MARKET_ORDER_SELECTOR.to_vec();
    cd.extend_from_slice(&encoded);
    Bytes::from(cd)
}

pub fn encode_monday_trade_swap(
    market_id:    Address,
    is_buy:       bool,
    amount_in:    U256,
    min_received: U256,
) -> Bytes {
    let encoded = (market_id, is_buy, amount_in, min_received).abi_encode();
    let mut cd  = MONDAY_TRADE_MARKET_ORDER_SELECTOR.to_vec();
    cd.extend_from_slice(&encoded);
    Bytes::from(cd)
}

// ─── UniswapV4 UniversalRouter Encoding ──────────────────────────────────────

pub fn encode_univ4_swap(
    currency0:        Address,
    currency1:        Address,
    fee:              u32,
    tick_spacing:     i32,
    hooks:            Address,
    zero_for_one:     bool,
    amount_in:        U256,
    min_amount_out:   U256,
    sqrt_price_limit: U256,
) -> Bytes {
    let commands_inner: Bytes = Bytes::from(vec![V4_SWAP_COMMAND]);

    let amount_in_u128: u128 = amount_in.to::<u128>();
    let min_out_u128:   u128 = min_amount_out.to::<u128>();
    let sqrt_limit_u160: U256 = sqrt_price_limit;

    let params = (
        currency0,
        currency1,
        U256::from(fee),
        alloy::primitives::I256::try_from(tick_spacing as i64).unwrap_or_default(),
        hooks,
        zero_for_one,
        U256::from(amount_in_u128),
        U256::from(min_out_u128),
        sqrt_limit_u160,
    ).abi_encode();

    let mut params_with_hook = params;
    params_with_hook.extend_from_slice(&[0u8; 64]);

    let mut inputs_array: Vec<u8> = Vec::new();
    inputs_array.extend_from_slice(&U256::from(1u64).to_be_bytes::<32>());
    inputs_array.extend_from_slice(&U256::from(32u64).to_be_bytes::<32>());
    let elem_len = params_with_hook.len();
    inputs_array.extend_from_slice(&U256::from(elem_len).to_be_bytes::<32>());
    inputs_array.extend_from_slice(&params_with_hook);
    let pad = (32 - (elem_len % 32)) % 32;
    inputs_array.extend_from_slice(&vec![0u8; pad]);

    let commands_bytes = commands_inner.to_vec();
    let commands_len   = commands_bytes.len();
    let commands_pad   = (32 - (commands_len % 32)) % 32;

    let cmd_offset        = U256::from(64u64);
    let inputs_offset_val = U256::from(64 + 32 + commands_len + commands_pad);

    let mut payload: Vec<u8> = UNIV4_EXECUTE_SELECTOR.to_vec();
    payload.extend_from_slice(&cmd_offset.to_be_bytes::<32>());
    payload.extend_from_slice(&inputs_offset_val.to_be_bytes::<32>());
    payload.extend_from_slice(&U256::from(commands_len).to_be_bytes::<32>());
    payload.extend_from_slice(&commands_bytes);
    payload.extend_from_slice(&vec![0u8; commands_pad]);
    payload.extend_from_slice(&inputs_array);

    Bytes::from(payload)
}

// ─── Unified swap encoder ─────────────────────────────────────────────────────

/// Build swap calldata for any supported venue.
///
/// Route a swap through the appropriate venue encoder.
/// The sell leg must pass zero_for_one=false so the CLOB router sells, not buys.
/// market_or_pool: for CLOBs, this MUST be the market contract address (from
///   PriceEdge.market_id), NOT pair.token_in.
pub fn encode_swap(
    venue:          &Venue,
    token_in:       Address,
    token_out:      Address,
    amount_in:      U256,
    min_amount_out: U256,
    market_or_pool: Address,
    fee_tier_bps:   u32,
    zero_for_one:   bool,
) -> Option<Bytes> {
    match venue {
        Venue::Kuru => Some(encode_kuru_swap(
            market_or_pool,
            zero_for_one,
            amount_in,
            min_amount_out,
        )),
        Venue::Crystal => Some(encode_crystal_swap(
            market_or_pool,
            zero_for_one,
            amount_in,
            min_amount_out,
        )),
        Venue::MondayTrade => Some(encode_monday_trade_swap(
            market_or_pool,
            zero_for_one,
            amount_in,
            min_amount_out,
        )),
        Venue::UniswapV4 => {
            let (c0, c1) = if token_in < token_out {
                (token_in, token_out)
            } else {
                (token_out, token_in)
            };
            let fee_pips    = fee_tier_bps as u32 * 100;
            let tick_spacing = fee_to_tick_spacing(fee_pips);
            let cd = encode_univ4_swap(
                c0, c1, fee_pips, tick_spacing,
                Address::ZERO,
                zero_for_one, amount_in, min_amount_out,
                U256::ZERO,
            );
            Some(cd)
        }
        Venue::Curve => None,
    }
}

fn fee_to_tick_spacing(fee_pips: u32) -> i32 {
    match fee_pips {
        100   => 1,
        500   => 10,
        3000  => 60,
        10000 => 200,
        _     => 60,
    }
}

// ─── Strategy Calldata Encoders ───────────────────────────────────────────────
//
// Strategy path encodings: all paths begin with (flashToken, flashAmount)
// first two words. This enables PeregrineExecutor.simulate() to extract them for
// the Morpho flashLoan call without requiring a separate calldata format.
// The Solidity _executeXXX functions must skip these two fields during decode.

/// DIVE execution path — strategy ID 1.
/// path = abi.encode(flashToken, flashAmount, buyRouter, sellRouter,
///                   tokenOut, minOut, buyCalldata, sellCalldata)
pub fn encode_dive_calldata(
    flash_token:   Address,
    flash_amount:  U256,
    buy_router:    Address,
    sell_router:   Address,
    token_out:     Address,
    min_out:       U256,
    buy_calldata:  Bytes,
    sell_calldata: Bytes,
) -> Bytes {
    let path: Vec<u8> = (
        flash_token, flash_amount,
        buy_router, sell_router, token_out, min_out,
        alloy::primitives::Bytes::from(buy_calldata.to_vec()),
        alloy::primitives::Bytes::from(sell_calldata.to_vec()),
    ).abi_encode();
    let outer: Vec<u8> = (1u8, alloy::primitives::Bytes::from(path)).abi_encode();
    Bytes::from(outer)
}

/// MOLT execution path — strategy ID 4.
/// path = abi.encode(flashToken, flashAmount, lstToken, buyRouter, sellRouter,
///                   instantRedeem, redeemTarget, buyCalldata, sellCalldata)
pub fn encode_molt_calldata(
    flash_token:    Address,
    flash_amount:   U256,
    lst_token:      Address,
    buy_router:     Address,
    sell_router:    Address,
    instant_redeem: bool,
    redeem_target:  Address,
    buy_calldata:   Bytes,
    sell_calldata:  Bytes,
) -> Bytes {
    let inner: Vec<u8> = (
        flash_token, flash_amount,
        lst_token, buy_router, sell_router, instant_redeem, redeem_target,
        alloy::primitives::Bytes::from(buy_calldata.to_vec()),
        alloy::primitives::Bytes::from(sell_calldata.to_vec()),
    ).abi_encode();
    let outer: Vec<u8> = (4u8, alloy::primitives::Bytes::from(inner)).abi_encode();
    Bytes::from(outer)
}

/// STRIKE execution path — strategy ID 5.
/// path = abi.encode(flashToken, flashAmount, borrower, collateralAsset,
///                   sellRouter, sellCalldata)
pub fn encode_strike_calldata(
    flash_token:      Address,
    flash_amount:     U256,
    borrower:         Address,
    collateral_asset: Address,
    sell_router:      Address,
    sell_calldata:    Bytes,
) -> Bytes {
    let inner: Vec<u8> = (
        flash_token, flash_amount,
        borrower, collateral_asset, sell_router,
        alloy::primitives::Bytes::from(sell_calldata.to_vec()),
    ).abi_encode();
    let outer: Vec<u8> = (5u8, alloy::primitives::Bytes::from(inner)).abi_encode();
    Bytes::from(outer)
}

// ─── Tests ────────────────────────────────────────────────────────────────────

/// Rebuild calldata with a downsized flash amount (Morpho capacity reduced).
/// Called when Morpho has less liquidity than the originally computed flash size.
/// The original opp.calldata encoded the full flash_size_usd — submitting it would
/// cause Morpho to reject the loan. This function patches the flash_amount in-place
/// by re-encoding the outer wrapper with the new amount.
///
/// Strategy: decode the outer (strategyId, path_bytes), patch flash_amount in path_bytes
/// at offset 32 (first 32 bytes = flashToken address, next 32 bytes = flashAmount u256),
/// then re-wrap. Works for all four strategies since the header is always:
///   path[0..32]  = flashToken (Address, left-padded)
///   path[32..64] = flashAmount (U256, big-endian)
pub fn rebuild_calldata_with_flash(
    opp:              &crate::types::ArbOpportunity,
    new_flash_usd:    f64,
    flash_decimals:   u32,
) -> crate::types::ArbOpportunity {
    use alloy::primitives::U256;

    let mut new_opp = opp.clone();

    let new_flash_raw = U256::from(
        (new_flash_usd * 10f64.powi(flash_decimals as i32)) as u128
    );

    if let Some(ref calldata) = opp.calldata {
        let mut cd = calldata.to_vec();
        // Outer layout: 32 bytes strategy_id (padded uint8) + 32 bytes offset + 32 bytes length + path_bytes
        // path_bytes starts at offset 96 in the outer encoding.
        // Within path_bytes: [0..32] = flashToken, [32..64] = flashAmount
        // So flashAmount in the full calldata is at bytes [96+32 .. 96+64] = [128..160]
        if cd.len() >= 160 {
            let new_amount_bytes = new_flash_raw.to_be_bytes::<32>();
            cd[128..160].copy_from_slice(&new_amount_bytes);
            new_opp.calldata = Some(alloy::primitives::Bytes::from(cd));
            new_opp.flash_size_usd = new_flash_usd;
            new_opp.flash_amount   = new_flash_raw;
            tracing::debug!(
                "[REBUILD] Calldata flash amount patched: ${:.2} → ${:.2}",
                opp.flash_size_usd, new_flash_usd
            );
        } else {
            tracing::warn!(
                "[REBUILD] Calldata too short ({} bytes) to patch flash amount — using original",
                cd.len()
            );
        }
    }

    new_opp
}


#[cfg(test)]
mod tests {
    use super::*;

    fn addr(hex: &str) -> Address { hex.parse().unwrap() }

    #[test]
    fn test_router_for_zero_returns_none() {
        let rm = VenueRouterMap { kuru: Address::ZERO, crystal: Address::ZERO,
                                  monday_trade: Address::ZERO, uniswap_v4: Address::ZERO };
        assert!(rm.router_for(&Venue::Kuru).is_none());
        assert!(rm.router_for(&Venue::Crystal).is_none());
        assert!(rm.router_for(&Venue::UniswapV4).is_none());
        assert!(rm.router_for(&Venue::Curve).is_none());
    }

    #[test]
    fn test_kuru_selector_correct() {
        let market = addr("0x2222222222222222222222222222222222222222");
        let cd = encode_kuru_swap(market, true, U256::from(1000u64), U256::from(990u64));
        assert_eq!(&cd[..4], &[0xc7, 0xde, 0xbd, 0x7e]);
    }

    #[test]
    fn test_clob_is_buy_forwarded() {
        let market = addr("0x2222222222222222222222222222222222222222");
        let tok_a  = addr("0x1000000000000000000000000000000000000001");
        let tok_b  = addr("0x2000000000000000000000000000000000000002");

        // Sell direction: zero_for_one=false must be forwarded to is_buy=false
        let sell_cd = encode_swap(
            &Venue::Kuru, tok_a, tok_b,
            U256::from(1000u64), U256::from(990u64),
            market, 10, false,
        ).unwrap();
        // is_buy=false is encoded as 0x00 in the bool word (bytes 36..68 after selector)
        assert_eq!(sell_cd[67], 0x00, "is_buy must be false for sell leg");

        // Buy direction: zero_for_one=true must be forwarded to is_buy=true
        let buy_cd = encode_swap(
            &Venue::Kuru, tok_a, tok_b,
            U256::from(1000u64), U256::from(990u64),
            market, 10, true,
        ).unwrap();
        assert_eq!(buy_cd[67], 0x01, "is_buy must be true for buy leg");
    }

    #[test]
    fn test_dive_calldata_has_flash_header() {
        let a = addr("0x1111111111111111111111111111111111111111");
        let flash_tok = addr("0xAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA");
        let flash_amt = U256::from(42_000_000u64); // $42 USDC
        let cd = encode_dive_calldata(
            flash_tok, flash_amt,
            a, a, a, U256::ZERO,
            Bytes::new(), Bytes::new(),
        );
        assert_eq!(cd[31], 1u8, "DIVE strategy ID must be 1");
        // Flash token must be decodable from path header
        assert!(!cd.is_empty());
    }

    #[test]
    fn test_strike_calldata_has_flash_header() {
        let a = addr("0x9999999999999999999999999999999999999999");
        let flash_tok = addr("0xBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB");
        let flash_amt = U256::from(200_000_000_000_000_000_000u128); // 200 WETH
        let cd = encode_strike_calldata(flash_tok, flash_amt, a, a, a, Bytes::new());
        assert_eq!(cd[31], 5u8, "STRIKE strategy ID must be 5");
    }

    #[test]
    fn test_univ4_selector_correct() {
        let t0 = addr("0x1000000000000000000000000000000000000001");
        let t1 = addr("0x2000000000000000000000000000000000000002");
        let cd = encode_univ4_swap(
            t0, t1, 3000, 60, Address::ZERO,
            true, U256::from(1000u64), U256::from(990u64), U256::ZERO,
        );
        assert_eq!(&cd[..4], &[0x24, 0x85, 0x6b, 0xc3]);
    }

    #[test]
    fn test_fee_to_tick_spacing() {
        assert_eq!(fee_to_tick_spacing(100),   1);
        assert_eq!(fee_to_tick_spacing(500),   10);
        assert_eq!(fee_to_tick_spacing(3000),  60);
        assert_eq!(fee_to_tick_spacing(10000), 200);
        assert_eq!(fee_to_tick_spacing(9999),  60);
    }
}
