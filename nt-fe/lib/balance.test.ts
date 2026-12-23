import { describe, expect, it } from "bun:test";
import Big from "@/lib/big";
import { availableBalance, hasPoolFunds, transformBalance } from "./balance";

const NEAR = Big(10).pow(24);

function pool(stakedBalance: Big, unstakedBalance: Big) {
    return {
        poolId: "x",
        stakedBalance,
        unstakedBalance,
        canWithdraw: false,
    };
}

describe("hasPoolFunds", () => {
    it("returns false for an empty pool", () => {
        expect(hasPoolFunds(pool(Big(0), Big(0)))).toBe(false);
    });

    it("returns true for a pool with only a pending unstaked balance", () => {
        // This is the exact PR scenario: tokens deposited into a staking
        // pool but not staked (e.g. pending withdrawal), so the only
        // non-zero field is `unstakedBalance`.
        expect(hasPoolFunds(pool(Big(0), NEAR.mul(5)))).toBe(true);
    });

    it("returns true for a pool with both staked and unstaked balances", () => {
        expect(hasPoolFunds(pool(NEAR.mul(10), NEAR.mul(3)))).toBe(true);
    });
});

describe("availableBalance for a lockup", () => {
    const lockup = (liquidOwnersBalance?: Big, unstaked = Big(0)) =>
        transformBalance({
            Vested: {
                total: NEAR.mul(3005).add(unstaked).toFixed(0),
                totalAllocated: NEAR.mul(3000).toFixed(0),
                storageLocked: NEAR.mul(3).toFixed(0),
                unvested: Big(0).toFixed(0),
                staked: NEAR.mul(2999).toFixed(0),
                unstakedBalance: unstaked.toFixed(0),
                canWithdraw: false,
                liquidOwnersBalance: liquidOwnersBalance?.toFixed(0),
            },
        }).balance;

    it("stops at what the contract allows", () => {
        // 3 NEAR adds up on paper, but the contract has not recorded the
        // staking rewards behind part of it.
        expect(availableBalance(lockup(NEAR)).eq(NEAR)).toBe(true);
    });

    it("keeps unstaked pool NEAR on top of the contract limit", () => {
        const available = availableBalance(lockup(NEAR, NEAR.mul(10)));
        expect(available.eq(NEAR.mul(11))).toBe(true);
    });

    it("keeps the computed amount when it is the lower one", () => {
        expect(availableBalance(lockup(NEAR.mul(50))).eq(NEAR.mul(3))).toBe(
            true,
        );
    });

    it("keeps the computed amount when no limit is sent", () => {
        expect(availableBalance(lockup()).eq(NEAR.mul(3))).toBe(true);
    });
});
