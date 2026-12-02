import { describe, expect, it } from "bun:test";
import type { BridgeAsset } from "@/hooks/use-bridge-tokens";
import {
    resolveBridgeChainId,
    resolveBridgeQuoteAssetId,
    resolveDirectDepositAddress,
    resolveSendTokenMeta,
} from "./deposit-transfer-resolve";

const assets = [
    {
        id: "usdc",
        symbol: "USDC",
        name: "USD Coin",
        icon: "",
        networks: [
            {
                id: "nep141:base-usdc.omft.near",
                name: "base",
                symbol: "USDC",
                chainId: "eth:8453",
                decimals: 6,
                quoteAssetId: "nep141:base-usdc.omft.near",
            },
            {
                id: "nep141:nbtc.bridge.near",
                name: "bitcoin",
                symbol: "BTC",
                chainId: "btc:mainnet",
                decimals: 8,
                quoteAssetId: "1cs_v1:btc:native",
            },
        ],
    },
] as BridgeAsset[];

describe("resolveSendTokenMeta", () => {
    it("derives the asset from the network id alone", () => {
        expect(
            resolveSendTokenMeta(assets, "nep141:base-usdc.omft.near"),
        ).toMatchObject({ assetId: "usdc", symbol: "USDC", decimals: 6 });
        expect(resolveSendTokenMeta(assets, "other:near")).toBeNull();
    });
});

describe("resolveBridgeQuoteAssetId", () => {
    it("returns the routing id the deposit modal sends", () => {
        expect(
            resolveBridgeQuoteAssetId(assets, "nep141:nbtc.bridge.near"),
        ).toBe("1cs_v1:btc:native");
        expect(
            resolveBridgeQuoteAssetId(assets, "nep141:base-usdc.omft.near"),
        ).toBe("nep141:base-usdc.omft.near");
    });

    it("falls back to the network id when the catalog lacks the row", () => {
        expect(resolveBridgeQuoteAssetId(assets, "nep141:unknown.near")).toBe(
            "nep141:unknown.near",
        );
        expect(resolveBridgeQuoteAssetId(assets, "")).toBeNull();
    });

    it("keeps chain resolution unchanged", () => {
        expect(resolveBridgeChainId(assets, "nep141:nbtc.bridge.near")).toBe(
            "btc:mainnet",
        );
    });
});

describe("resolveDirectDepositAddress", () => {
    const treasuryId = "devdao.sputnik-dao.near";
    const direct = (
        networkId: string,
        chainId: string | undefined,
        isConfidential = false,
    ) =>
        resolveDirectDepositAddress({
            treasuryId,
            isConfidential,
            networkId,
            chainId,
        });

    it("sends NEAR-chain deposits of a public treasury to its own account", () => {
        expect(direct("nep141:usdc.near", "near:mainnet")).toBe(treasuryId);
        expect(direct("other:near", undefined)).toBe(treasuryId);
        expect(direct("near.com:direct", undefined, true)).toBe(treasuryId);
        expect(direct("near.com", undefined, true)).toBe(
            `nearcom:${treasuryId}`,
        );
    });

    it("leaves bridged chains to the treasury's deposit set", () => {
        expect(
            direct(
                "nep141:sol-5ce3bf3a31af18be40ba30f721101b4341690186.omft.near",
                "sol:mainnet",
            ),
        ).toBeNull();
        expect(direct("nep141:usdc.near", undefined)).toBeNull();
        expect(direct("nep141:usdc.near", "near:mainnet", true)).toBeNull();
    });
});
