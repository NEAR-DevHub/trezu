import { getNetworkDisplayName } from "@/components/token-display";
import {
    NEAR_COM_DIRECT_NETWORK_ID,
    NEAR_NETWORK_ID,
} from "@/constants/network-ids";
import type { BridgeAsset } from "@/hooks/use-bridge-tokens";
import type { ChainIcons, Treasury } from "@/lib/api";
import { withNearComAddressPrefix } from "@/lib/nearcom-address";
import {
    isInternalNetworkId,
    OTHER_NEAR_NETWORK_ID,
} from "./deposit-asset-catalog";

export type SendTokenMeta = {
    /** Bridge asset id (e.g. "usdc") for payments `?token=`. */
    assetId: string;
    /** Intents network id for payments `?network=` exact destination match. */
    networkId: string;
    symbol: string;
    /** Display label (e.g. "Ethereum", "BNB Chain"). */
    networkName: string;
    /** Raw bridge network name (e.g. "eth", "bsc"). */
    bridgeNetworkName: string;
    icon: string;
    chainIcons?: ChainIcons;
    minDepositAmount?: string;
    decimals: number;
};

/** Display metadata for a pay link: a catalog network id names one asset on one chain. */
export function resolveSendTokenMeta(
    bridgeAssets: BridgeAsset[],
    networkId: string,
): SendTokenMeta | null {
    for (const asset of bridgeAssets) {
        const network = asset.networks.find((item) => item.id === networkId);
        if (!network) continue;
        const symbol = network.symbol || asset.name;
        return {
            assetId: asset.id,
            networkId: network.id,
            symbol,
            networkName: getNetworkDisplayName(network.name),
            bridgeNetworkName: network.name,
            icon: asset.icon || symbol.charAt(0).toUpperCase() || "?",
            chainIcons: network.chainIcons ?? undefined,
            minDepositAmount: network.minDepositAmount,
            decimals: network.decimals ?? 0,
        };
    }
    return null;
}

/** Bridge RPC chain id for an intents asset / network id from status. */
export function resolveBridgeChainId(
    bridgeAssets: BridgeAsset[],
    networkId: string,
): string | null {
    if (!networkId) return null;
    for (const asset of bridgeAssets) {
        const network = asset.networks.find((item) => item.id === networkId);
        if (network) return network.chainId || network.id;
    }
    return networkId;
}

/**
 * The 1Click routing id for a catalog network row: what the deposit modal
 * sends as `tokenId` (may be `1cs_v1:`), so the share page asks the backend
 * for the same asset. Falls back to the network id, which is the routing id
 * for most rows, when the catalog does not list it.
 */
export function resolveBridgeQuoteAssetId(
    bridgeAssets: BridgeAsset[],
    networkId: string,
): string | null {
    if (!networkId) return null;
    for (const asset of bridgeAssets) {
        const network = asset.networks.find((item) => item.id === networkId);
        if (network) return network.quoteAssetId || network.id;
    }
    return networkId;
}

/**
 * The treasury's own account when `networkId` deposits straight into it;
 * null when the address comes from the treasury's bridge deposit set.
 */
export function resolveDirectDepositAddress({
    treasuryId,
    isConfidential,
    networkId,
    chainId,
}: {
    treasuryId: string;
    isConfidential: boolean;
    networkId: string;
    chainId: string | undefined;
}): string | null {
    if (isInternalNetworkId(networkId)) {
        return withNearComAddressPrefix(treasuryId);
    }
    if (networkId === NEAR_COM_DIRECT_NETWORK_ID) return treasuryId;
    // Confidential treasuries take every chain, NEAR included, through intents.
    if (
        !isConfidential &&
        (networkId === OTHER_NEAR_NETWORK_ID ||
            chainId?.toLowerCase().includes(NEAR_NETWORK_ID))
    ) {
        return treasuryId;
    }
    return null;
}

export type PayWithTrezuNextStep =
    | { kind: "create" }
    | { kind: "pay"; payerTreasuryId: string }
    | { kind: "choose" };

export type PayWithTrezuTreasuryFilter = {
    destinationTreasuryId?: string;
    /** Confidential share: only confidential member treasuries can pay. */
    confidentialOnly?: boolean;
};

/**
 * Pick the next Pay-with-Trezu step from member treasuries.
 * Excludes the destination treasury so users don't pay into themselves.
 * 0 remaining → create, 1 → pay directly, 2+ → choose in modal.
 */
export function resolvePayWithTrezuNextStep(
    treasuries: Treasury[],
    options?: PayWithTrezuTreasuryFilter | string,
): PayWithTrezuNextStep {
    // Backward-compatible: older callers passed destination id as the 2nd arg.
    const filter: PayWithTrezuTreasuryFilter =
        typeof options === "string"
            ? { destinationTreasuryId: options }
            : (options ?? {});

    const members = treasuries.filter((treasury) => {
        if (!treasury.isMember) return false;
        if (
            filter.destinationTreasuryId &&
            treasury.daoId === filter.destinationTreasuryId
        ) {
            return false;
        }
        if (filter.confidentialOnly && !treasury.isConfidential) {
            return false;
        }
        return true;
    });
    if (members.length === 0) return { kind: "create" };
    if (members.length === 1) {
        return { kind: "pay", payerTreasuryId: members[0].daoId };
    }
    return { kind: "choose" };
}
