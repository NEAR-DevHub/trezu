import { describe, expect, it } from "bun:test";
import { computeQuoteNetworkFee } from "./intents-fee";

describe("computeQuoteNetworkFee", () => {
    it("is amount in minus amount out", () => {
        expect(
            computeQuoteNetworkFee({
                amountInFormatted: "100.2",
                amountOutFormatted: "100",
            }),
        ).toBe("0.2");
    });

    it("uses the expected spend when slippage raised amountIn", () => {
        expect(
            computeQuoteNetworkFee({
                amountInFormatted: "2003.894842",
                amountOutFormatted: "2000",
                amountIn: "2003894842",
                minAmountIn: "2002894842",
            }),
        ).toBe("2.894842");
    });

    it("returns undefined when there is no fee or a side is invalid", () => {
        expect(
            computeQuoteNetworkFee({
                amountInFormatted: "100",
                amountOutFormatted: "100",
            }),
        ).toBeUndefined();
        expect(
            computeQuoteNetworkFee({
                amountInFormatted: "abc",
                amountOutFormatted: "100",
            }),
        ).toBeUndefined();
    });
});
