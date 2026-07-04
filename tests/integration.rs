// tests/integration.rs — Full-path integration tests
// Run with: cargo test --test integration

#[cfg(test)]
mod integration {
    use peregrine::types::{
        ArbOpportunity, BorrowPosition, FlashSource, LstState, Strategy, Venue,
    };
    use peregrine::venue_router::{
        VenueRouterMap, encode_dive_calldata, encode_strike_calldata,
        encode_molt_calldata, encode_swap,
    };
    use alloy::primitives::{Address, Bytes, U256};

    // ── Helpers ──────────────────────────────────────────────────────────────

    fn addr(hex: &str) -> Address { hex.parse().unwrap() }

    fn nonzero_router_map() -> VenueRouterMap {
        VenueRouterMap {
            kuru:         addr("0x1111111111111111111111111111111111111111"),
            crystal:      addr("0x2222222222222222222222222222222222222222"),
            monday_trade: addr("0x3333333333333333333333333333333333333333"),
            uniswap_v4:   addr("0x4444444444444444444444444444444444444444"),
        }
    }

    fn zero_router_map() -> VenueRouterMap {
        VenueRouterMap {
            kuru: Address::ZERO, crystal: Address::ZERO,
            monday_trade: Address::ZERO, uniswap_v4: Address::ZERO,
        }
    }

    // ── Test 1: DIVE calldata — correct strategy ID, non-empty ───────────────

    #[test]
    fn test_dive_calldata_not_empty() {
        let rm = nonzero_router_map();
        let tok_in   = addr("0xAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA");
        let tok_out  = addr("0xBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB");
        // FIX CE-9: flash_amount must be U256. Previously rm.crystal (Address) was
        // passed here, causing a type mismatch compile error.
        let flash    = U256::from(1_000_000u64); // $1 in USDC units
        let min_out  = U256::from(990_000u64);

        let buy_cd  = encode_swap(&Venue::Kuru, tok_in, tok_out, flash, U256::ZERO, tok_in, 10, true)
            .unwrap_or_default();
        let sell_cd = encode_swap(&Venue::Kuru, tok_out, tok_in, U256::MAX, min_out, tok_out, 10, false)
            .unwrap_or_default();

        // Correct arg order: (flash_token, flash_amount, buy_router, sell_router,
        //                      token_out, min_out, buy_calldata, sell_calldata)
        let cd = encode_dive_calldata(
            tok_in,    // flash_token
            flash,     // flash_amount  ← U256 (was Address before, causing CE-9)
            rm.kuru,   // buy_router
            rm.crystal,// sell_router
            tok_out,   // token_out
            min_out,   // min_out
            buy_cd,
            sell_cd,
        );

        assert!(!cd.is_empty(), "DIVE calldata must not be empty");
        // strategy ID 1 is ABI-encoded as uint8 padded to 32 bytes; byte[31] = 1
        assert_eq!(cd[31], 1u8, "Strategy ID must be 1 for DIVE");
        // buy_router is in the path bytes — verify it's not Address::ZERO
        let buy_router_word = &cd[64..96];
        let is_zero = buy_router_word.iter().all(|b| *b == 0);
        assert!(!is_zero, "buy_router must not be Address::ZERO");
    }

    // ── Test 2: STRIKE calldata — correct strategy ID, non-empty ─────────────

    #[test]
    fn test_strike_calldata_not_empty() {
        let rm = nonzero_router_map();
        let borrower         = addr("0xCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCC");
        let collateral_asset = addr("0xDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDD");
        let debt_asset       = addr("0xEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEE");
        let flash_amount     = U256::from(50_000_000_000u128); // $50k USDC

        let sell_cd = encode_swap(
            &Venue::Kuru, collateral_asset, debt_asset,
            U256::MAX, U256::ZERO, collateral_asset, 10, false,
        ).unwrap_or_default();

        // FIX CE-9 (STRIKE): signature is (flash_token, flash_amount, borrower,
        //   collateral_asset, sell_router, sell_calldata)
        let cd = encode_strike_calldata(
            debt_asset,      // flash_token = debt asset (what we flash to repay)
            flash_amount,    // flash_amount
            borrower,        // borrower
            collateral_asset,// collateral_asset
            rm.kuru,         // sell_router
            sell_cd,         // sell_calldata
        );

        assert!(!cd.is_empty(), "STRIKE calldata must not be empty");
        assert_eq!(cd[31], 5u8, "Strategy ID must be 5 for STRIKE");
    }

    // ── Test 3: MOLT calldata — correct strategy ID, non-empty ───────────────

    #[test]
    fn test_molt_calldata_not_empty() {
        let rm      = nonzero_router_map();
        let lst     = addr("0xF111111111111111111111111111111111111111");
        let mon     = addr("0xF222222222222222222222222222222222222222");
        let flash_a = U256::from(1_000_000_000_000_000_000u64); // 1 MON (18 dec)

        let buy_cd  = encode_swap(&Venue::Kuru, mon, lst, flash_a, U256::ZERO, lst, 10, true)
            .unwrap_or_default();
        let sell_cd = encode_swap(&Venue::Crystal, lst, mon, U256::MAX, U256::ZERO, lst, 10, false)
            .unwrap_or_default();

        // FIX CE-9 (MOLT): signature is (flash_token, flash_amount, lst_token,
        //   buy_router, sell_router, instant_redeem, redeem_target,
        //   buy_calldata, sell_calldata)
        let cd = encode_molt_calldata(
            mon,      // flash_token
            flash_a,  // flash_amount (18-dec MON units)
            lst,      // lst_token
            rm.kuru,  // buy_router
            rm.crystal,// sell_router (different venue from buy — fixes H-1)
            false,    // instant_redeem = false → Mode A
            mon,      // redeem_target
            buy_cd,
            sell_cd,
        );

        assert!(!cd.is_empty(), "MOLT calldata must not be empty");
        assert_eq!(cd[31], 4u8, "Strategy ID must be 4 for MOLT");
    }

    // ── Test 4: PULSE calldata — correct strategy ID, non-empty ──────────────

    #[test]
    fn test_pulse_calldata_not_empty() {
        use alloy::sol_types::SolValue;

        let rm    = nonzero_router_map();
        let asset = addr("0xF333333333333333333333333333333333333333");
        let quote = addr("0xF444444444444444444444444444444444444444"); // flash_token
        let flash = U256::from(1_000_000u64);
        let min_o = U256::from(990_000u64);

        let buy_cd  = encode_swap(&Venue::Kuru, quote, asset, flash, U256::ZERO, quote, 10, true)
            .unwrap_or_default();
        let sell_cd = encode_swap(&Venue::Kuru, asset, quote, U256::MAX, min_o, asset, 10, false)
            .unwrap_or_default();

        // FIX CR-3 / CE-9: PULSE inner must start with (flashToken, flashAmount)
        // to match the _executePULSE Solidity decoder's expected layout.
        let inner: Vec<u8> = (
            quote, flash,   // header: (flashToken, flashAmount)
            asset, quote,
            rm.kuru, rm.crystal,
            min_o,
            alloy::primitives::Bytes::from(buy_cd.to_vec()),
            alloy::primitives::Bytes::from(sell_cd.to_vec()),
        ).abi_encode();
        let outer: Vec<u8> = (7u8, alloy::primitives::Bytes::from(inner)).abi_encode();
        let cd = Bytes::from(outer);

        assert!(!cd.is_empty(), "PULSE calldata must not be empty");
        assert_eq!(cd[31], 7u8, "Strategy ID must be 7 for PULSE");
    }

    // ── Test 5: Zero routers → router_for returns None ───────────────────────

    #[test]
    fn test_no_fire_with_zero_routers() {
        let rm = zero_router_map();
        assert!(rm.router_for(&Venue::Kuru).is_none(),       "Zero kuru → None");
        assert!(rm.router_for(&Venue::Crystal).is_none(),    "Zero crystal → None");
        assert!(rm.router_for(&Venue::UniswapV4).is_none(),  "Zero univ4 → None");
        assert!(rm.router_for(&Venue::MondayTrade).is_none(),"Zero monday → None");
        assert!(rm.router_for(&Venue::Curve).is_none(),      "Curve always None");
    }

    // ── Test 6: Real router address → router_for returns Some ────────────────

    #[test]
    fn test_real_router_returns_some() {
        let rm = nonzero_router_map();
        assert!(rm.router_for(&Venue::Kuru).is_some());
        assert!(rm.router_for(&Venue::Crystal).is_some());
        assert!(rm.router_for(&Venue::UniswapV4).is_some());
        assert!(rm.router_for(&Venue::MondayTrade).is_some());
        assert!(rm.router_for(&Venue::Curve).is_none()); // Curve always None
    }

    // ── Test 7: STRIKE strategy uses per-asset liquidation_bonus ─────────────

    #[test]
    fn test_strike_uses_per_asset_bonus() {
        let pos = BorrowPosition {
            borrower:              Address::ZERO,
            collateral_asset:      Address::ZERO,
            collateral_usd:        110_000.0,
            collateral_amount_raw: U256::ZERO,
            collateral_decimals:   6,
            debt_asset:            Address::ZERO,
            debt_usd:              100_000.0,
            debt_amount:           U256::ZERO,
            health_factor:         0.95,
            liq_threshold:         0.825,
            last_updated_block:    0,
            pre_signed_tx:         None,
            pre_sign_block:        0,
            liquidation_bonus:     0.08, // 8% — per-asset, not hardcoded 5%
        };
        let profit = pos.liquidation_profit_usd();
        assert!((profit - 8_000.0).abs() < 0.01,
            "8% of $100k = $8000, got ${:.2}", profit);
    }

    // ── Test 8: AMM price impact model ───────────────────────────────────────

    #[test]
    fn test_amm_output_constant_product() {
        use peregrine::sizing::amm_output;
        let out = amm_output(1_000_000.0, 1_000_000.0, 10_000.0, 0.003);
        assert!(out > 0.0,      "Output must be positive");
        assert!(out < 10_000.0, "Output must be less than input (price impact)");
        assert!(out > 9_900.0,  "Output must be >9900 for this pool size");
    }

    // ── Test 9: Sizing iteration terminates ──────────────────────────────────

    #[test]
    fn test_sizing_iteration_terminates() {
        use peregrine::sizing::compute_flash_size;
        let (_, _, recommended) = compute_flash_size(1e15, 1e15, 2.0, 0.0);
        assert!(recommended > 0.0);
        assert!(recommended.is_finite());
    }

    // ── Test 10: PriceEdge fee falls back to venue default when bps=0 ─────────

    #[test]
    fn test_price_edge_fee_fallback() {
        use peregrine::types::PriceEdge;
        let mut edge = PriceEdge::default();
        edge.venue = Venue::Kuru;
        edge.fee_tier_bps = 0;
        assert!((edge.fee() - 0.001).abs() < 1e-9, "Should fall back to Kuru default 0.001");

        edge.fee_tier_bps = 30;
        assert!((edge.fee() - 0.003).abs() < 1e-9, "30 bps = 0.003");
    }

    // ── Test 11: UniV4 encoder is fully wired ────────────────────────────────

    #[test]
    fn test_univ4_fully_wired_returns_some() {
        let t0: Address = "0x1000000000000000000000000000000000000001".parse().unwrap();
        let t1: Address = "0x2000000000000000000000000000000000000002".parse().unwrap();
        let result = encode_swap(
            &Venue::UniswapV4, t0, t1,
            U256::from(1000u64), U256::from(990u64),
            Address::ZERO, 30, true,
        );
        assert!(result.is_some(), "UniV4 must return Some — encoder is fully wired");
        let cd = result.unwrap();
        assert!(!cd.is_empty(), "UniV4 calldata must not be empty");
        // UniversalRouter execute() selector: 0x24856bc3
        assert_eq!(&cd[..4], &[0x24u8, 0x85, 0x6b, 0xc3],
            "UniV4 selector mismatch: expected execute(bytes,bytes[]) = 0x24856bc3");
        assert!(cd.iter().any(|&b| b == 0x10u8),
            "V4_SWAP command byte 0x10 must appear in calldata");
    }
}
