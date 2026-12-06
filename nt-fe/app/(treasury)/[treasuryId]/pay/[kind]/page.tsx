"use client";

import { Clock, Link2, Zap } from "lucide-react";
import Link from "next/link";
import {
    useParams,
    usePathname,
    useRouter,
    useSearchParams,
} from "next/navigation";
import { useLocale, useTranslations } from "next-intl";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { toast } from "sonner";
import { Button } from "@/components/button";
import { PageCard } from "@/components/card";
import Logo from "@/components/icons/logo";
import { PageComponentLayout } from "@/components/page-component-layout";
import { Skeleton } from "@/components/ui/skeleton";
import { WarningMessage } from "@/components/warning-message";
import { NEAR_COM_NETWORK_ID } from "@/constants/network-ids";
import { NEAR_COM_ICON } from "@/constants/token";
import { ActivityStatusPill } from "@/features/activity/components/activity-status-pill";
import type { ActivityStatus } from "@/features/activity/utils/history-utils";
import { useTokenCatalog } from "@/hooks/use-bridge-tokens";
import { useDepositTracker } from "@/hooks/use-deposit-tracker";
import { useTreasury } from "@/hooks/use-treasury";
import { useTreasuryDepositAddress } from "@/hooks/use-treasury-deposit-address";
import {
    buildNearComSendHref,
    NEAR_COM_SEND_INTERNAL_NETWORK,
    withNearComAddressPrefix,
} from "@/lib/nearcom-address";
import { useNear } from "@/stores/near-store";
import { DepositConfidentialSourceTabs } from "../../dashboard/components/deposit/deposit-confidential-source-tabs";
import { DepositPayTreasuryModal } from "../../dashboard/components/deposit/deposit-pay-treasury-modal";
import {
    DepositReceiveCard,
    DepositReceiveCardSkeleton,
} from "../../dashboard/components/deposit/deposit-receive-card";
import {
    buildExternalReceiveCopy,
    buildInternalReceiveCopy,
    resolveMinDepositCopy,
} from "../../dashboard/components/deposit/deposit-receive-copy";
import { DepositTrackerPanel } from "../../dashboard/components/deposit/deposit-tracker-panel";
import {
    resolveBridgeChainId,
    resolveBridgeQuoteAssetId,
    resolveDirectDepositAddress,
    resolvePayWithTrezuNextStep,
    resolveSendTokenMeta,
} from "../../dashboard/components/deposit/deposit-transfer-resolve";
import { DepositTransferSummary } from "../../dashboard/components/deposit/deposit-transfer-summary";
import {
    buildPaymentsDeepLink,
    CHOOSE_PAYER_QUERY,
    getAbsoluteTransferUrl,
    parsePayShareKind,
    withChoosePayerParam,
    withoutChoosePayerParam,
} from "../../dashboard/components/deposit/deposit-transfer-url";
import type { ConfidentialOrigin } from "../../dashboard/components/deposit/deposit-types";
import { formatMinDepositDisplay } from "../../dashboard/components/deposit/format-min-deposit";

/** Public addresses are reusable: in-flight deposits seen this long before the page opened still count. */
const TRACKER_IN_FLIGHT_LOOKBACK_MS = 10 * 60 * 1000;

/** Header pill for the tracked deposits: processing beats failed beats completed. */
function trackerPillStatus(deposits: { status: string }[]): ActivityStatus {
    if (
        deposits.some(
            (d) => d.status !== "ledger_confirmed" && d.status !== "failed",
        )
    ) {
        return "pending";
    }
    if (deposits.every((d) => d.status === "failed")) return "failed";
    return null;
}

export default function PaySharePage() {
    const t = useTranslations("depositModal");
    const locale = useLocale();
    const router = useRouter();
    const pathname = usePathname();
    const searchParams = useSearchParams();
    const params = useParams<{ kind?: string }>();
    const { accountId, isInitializing } = useNear();
    const { treasuryId, config, treasuries, isConfidential, isLoading } =
        useTreasury();
    const resumedChoosePayerRef = useRef(false);
    const [pickerOpen, setPickerOpen] = useState(false);

    const kind = parsePayShareKind(params.kind);
    const networkId = searchParams.get("network") || "";
    const shouldOpenPicker = searchParams.get(CHOOSE_PAYER_QUERY) === "1";
    const confidentialOrigin: ConfidentialOrigin =
        searchParams.get("source") === "nearcom" ? "nearcom" : "trezu";

    const isPublicShare = kind === "public";
    const isConfidentialWalletShare = isPublicShare && isConfidential;
    const isPublicTreasuryShare = isPublicShare && !isConfidential;

    const isShareIncomplete =
        !kind || (isPublicShare && !isLoading && !networkId);

    const setConfidentialOrigin = useCallback(
        (origin: ConfidentialOrigin) => {
            if (kind !== "confidential") return;
            const next = new URLSearchParams(searchParams.toString());
            next.set("source", origin);
            const qs = next.toString();
            router.replace(`${pathname}${qs ? `?${qs}` : ""}`, {
                scroll: false,
            });
        },
        [kind, searchParams, pathname, router],
    );

    useEffect(() => {
        if (!treasuryId) return;
        if (isShareIncomplete) {
            router.replace(`/${treasuryId}/dashboard/deposit`);
        }
    }, [treasuryId, isShareIncomplete, router]);

    const recipientDaoId = treasuryId || "";
    const treasuryDisplayName = config?.name || recipientDaoId;

    const { data: bridgeAssets = [], isFetched: isCatalogFetched } =
        useTokenCatalog({
            enabled: isPublicShare,
            kind: "deposit",
        });

    const catalogNetwork = useMemo(
        () =>
            bridgeAssets
                .flatMap((asset) => asset.networks)
                .find((network) => network.id === networkId),
        [bridgeAssets, networkId],
    );

    const bridgeChainId = useMemo(() => {
        if (!networkId) return null;
        return resolveBridgeChainId(bridgeAssets, networkId) || networkId;
    }, [bridgeAssets, networkId]);

    // The backend wants the routing id the modal used, which the catalog row
    // for `network` carries.
    const quoteTokenId = useMemo(
        () => resolveBridgeQuoteAssetId(bridgeAssets, networkId),
        [bridgeAssets, networkId],
    );

    // The address is always derived for the treasury in the path, never
    // taken from the link, so a crafted link cannot redirect payments.
    const canResolveAddress =
        isPublicShare && !!treasuryId && !isLoading && isCatalogFetched;
    const directAddress = canResolveAddress
        ? resolveDirectDepositAddress({
              treasuryId,
              isConfidential,
              networkId,
              chainId: catalogNetwork?.chainId,
          })
        : null;
    const needsBridgeAddress =
        canResolveAddress && !directAddress && !!catalogNetwork;

    const {
        address: bridgeAddress,
        memo: bridgeMemo,
        quoteDepositAddress,
        hasFetched: hasFetchedBridge,
    } = useTreasuryDepositAddress({
        enabled: needsBridgeAddress,
        bridgeChainId,
        treasuryId,
        tokenId: quoteTokenId,
    });

    const sendTokenMeta = useMemo(
        () =>
            isPublicShare
                ? resolveSendTokenMeta(bridgeAssets, networkId)
                : null,
        [isPublicShare, bridgeAssets, networkId],
    );

    // Live deposit progress for the payer, scoped to the treasury's quote
    // address (confidential) or the bridge chain (public), from page open.
    const [pageShownAtMs] = useState(() => Date.now());
    const { deposits: visibleDeposits } = useDepositTracker({
        enabled:
            isPublicShare &&
            !isLoading &&
            (isConfidentialWalletShare
                ? !!quoteDepositAddress
                : !!bridgeChainId),
        accountId: treasuryId,
        chain: isPublicTreasuryShare ? bridgeChainId : null,
        quoteDepositAddress: isConfidentialWalletShare
            ? quoteDepositAddress
            : null,
        shownAtMs: pageShownAtMs,
        inFlightLookbackMs: TRACKER_IN_FLIGHT_LOOKBACK_MS,
    });
    const hasTrackedDeposits = visibleDeposits.length > 0;

    const isStatusLoading =
        isPublicShare &&
        (!canResolveAddress || (needsBridgeAddress && !hasFetchedBridge));

    const depositAddress =
        kind === "confidential"
            ? withNearComAddressPrefix(recipientDaoId)
            : (directAddress ?? bridgeAddress ?? "");

    const minDepositDisplay = useMemo(
        () =>
            formatMinDepositDisplay(
                sendTokenMeta?.minDepositAmount,
                sendTokenMeta?.decimals ?? 0,
            ),
        [sendTokenMeta?.minDepositAmount, sendTokenMeta?.decimals],
    );

    const isConfidentialShare = kind === "confidential";
    const isConfidentialNearcomShare =
        isConfidentialShare && confidentialOrigin === "nearcom";

    const receiveCard = useMemo(() => {
        if (isConfidentialShare) return buildInternalReceiveCopy(t);
        if (!depositAddress) return null;
        const network = sendTokenMeta?.networkName || networkId;
        return buildExternalReceiveCopy(t, {
            symbol: sendTokenMeta?.symbol ?? "",
            network,
            locale,
            minCopy: resolveMinDepositCopy({
                minDepositRaw: sendTokenMeta?.minDepositAmount,
                decimals: sendTokenMeta?.decimals ?? 0,
                priceUsd: null,
                minDepositDisplay,
                // Direct deposits land on the treasury account: no 1Click floor.
                usdFloor: !directAddress,
            }),
            centerIcon: sendTokenMeta?.chainIcons?.icon
                ? { icon: sendTokenMeta.chainIcons.icon, name: network }
                : null,
            // Synthetic rows (`other:near`) take any token: no catalog asset.
            anyToken: !sendTokenMeta,
        });
    }, [
        isConfidentialShare,
        depositAddress,
        directAddress,
        sendTokenMeta,
        networkId,
        minDepositDisplay,
        locale,
        t,
    ]);

    const paymentPrefill = useMemo(() => {
        // near.com CTA opens near.com/home — no Trezu payments prefill.
        if (isConfidentialNearcomShare) return null;
        if (kind === "public") {
            // Exact ids for payments matching — not display names or JSON blobs.
            if (
                !depositAddress ||
                !sendTokenMeta?.assetId ||
                !sendTokenMeta?.networkId
            ) {
                return null;
            }
            return {
                address: depositAddress,
                token: sendTokenMeta.assetId,
                network: sendTokenMeta.networkId,
            };
        }
        if (!recipientDaoId) return null;
        // Confidential Trezu pays via near.com into the nearcom:-prefixed DAO id.
        return {
            address: withNearComAddressPrefix(recipientDaoId),
            networks: NEAR_COM_NETWORK_ID,
        };
    }, [
        isConfidentialNearcomShare,
        kind,
        depositAddress,
        sendTokenMeta,
        recipientDaoId,
    ]);

    const payWithTrezuFilter = useMemo(
        () => ({
            destinationTreasuryId: recipientDaoId,
            confidentialOnly:
                isConfidentialShare && !isConfidentialNearcomShare,
        }),
        [recipientDaoId, isConfidentialShare, isConfidentialNearcomShare],
    );

    const currentSharePath = withoutChoosePayerParam(
        `${pathname}?${searchParams.toString()}`,
    );

    const stripChoosePayerParam = useCallback(() => {
        if (!shouldOpenPicker) return;
        router.replace(currentSharePath, { scroll: false });
    }, [shouldOpenPicker, currentSharePath, router]);

    const goToPayerTreasury = useCallback(
        (payerTreasuryId: string) => {
            if (!paymentPrefill) {
                toast.error(t("transfer.payRequiresTreasury"));
                return;
            }
            stripChoosePayerParam();
            router.push(buildPaymentsDeepLink(payerTreasuryId, paymentPrefill));
        },
        [paymentPrefill, stripChoosePayerParam, router, t],
    );

    const continuePayWithTrezu = useCallback(() => {
        if (!paymentPrefill) {
            toast.error(t("transfer.payRequiresTreasury"));
            return;
        }

        const next = resolvePayWithTrezuNextStep(
            treasuries,
            payWithTrezuFilter,
        );
        if (next.kind === "create") {
            stripChoosePayerParam();
            router.push("/create");
            return;
        }
        if (next.kind === "pay") {
            goToPayerTreasury(next.payerTreasuryId);
            return;
        }
        setPickerOpen(true);
    }, [
        paymentPrefill,
        treasuries,
        payWithTrezuFilter,
        router,
        t,
        stripChoosePayerParam,
        goToPayerTreasury,
    ]);

    const payWithTrezuStep = useMemo(() => {
        if (!accountId || isInitializing || isLoading) return null;
        return resolvePayWithTrezuNextStep(treasuries, payWithTrezuFilter);
    }, [accountId, isInitializing, isLoading, treasuries, payWithTrezuFilter]);

    const showPicker =
        pickerOpen ||
        (shouldOpenPicker &&
            !!paymentPrefill &&
            payWithTrezuStep?.kind === "choose");

    useEffect(() => {
        if (!shouldOpenPicker || isInitializing || isLoading) return;
        if (!accountId || resumedChoosePayerRef.current) return;
        if (!paymentPrefill || !payWithTrezuStep) return;
        if (payWithTrezuStep.kind === "choose") return;

        resumedChoosePayerRef.current = true;
        continuePayWithTrezu();
    }, [
        shouldOpenPicker,
        accountId,
        isInitializing,
        isLoading,
        paymentPrefill,
        payWithTrezuStep,
        continuePayWithTrezu,
    ]);

    const handleCopyLink = async () => {
        const url = getAbsoluteTransferUrl(currentSharePath);
        try {
            await navigator.clipboard.writeText(url);
            toast.success(t("linkCopied"));
        } catch {
            toast.error(t("errors.fetchFailed"));
        }
    };

    const handlePayWithNearcom = () => {
        if (!recipientDaoId) return;
        window.open(
            buildNearComSendHref({
                network: NEAR_COM_SEND_INTERNAL_NETWORK,
                recipient: withNearComAddressPrefix(recipientDaoId),
            }),
            "_blank",
            "noopener,noreferrer",
        );
    };

    const handlePayWithTrezu = () => {
        if (!paymentPrefill) {
            toast.error(t("transfer.payRequiresTreasury"));
            return;
        }

        if (!accountId) {
            const returnTo = withChoosePayerParam(currentSharePath);
            router.push(`/login?returnTo=${encodeURIComponent(returnTo)}`);
            return;
        }

        if (isLoading) return;
        continuePayWithTrezu();
    };

    const handlePayCta = () => {
        if (isConfidentialNearcomShare) {
            handlePayWithNearcom();
            return;
        }
        handlePayWithTrezu();
    };

    const handlePickerOpenChange = (open: boolean) => {
        setPickerOpen(open);
        if (!open) stripChoosePayerParam();
    };

    const handleSelectPayerTreasury = (payerTreasuryId: string) => {
        setPickerOpen(false);
        goToPayerTreasury(payerTreasuryId);
    };

    const pageTitle =
        kind === "confidential" || isConfidential
            ? t("transfer.titleConfidential")
            : t("transfer.title");

    if (isShareIncomplete) {
        return null;
    }

    return (
        <PageComponentLayout
            title={pageTitle}
            hideCollapseButton
            hideAppWarningBanner
            logo={
                <Link href="/">
                    <Logo size="sm" />
                </Link>
            }
        >
            <div className="flex justify-center w-full md:mt-4">
                <PageCard className="w-full max-w-136 gap-4">
                    {isStatusLoading ? (
                        <div data-testid="deposit-transfer-status-skeleton">
                            <div className="flex flex-col items-start gap-2 sm:flex-row sm:justify-between sm:gap-3 pb-3 border-b border-general-border mb-3">
                                <Skeleton className="h-7 w-56" />
                                <Skeleton className="h-6 w-36 rounded-full" />
                            </div>
                            <DepositReceiveCardSkeleton
                                tone={isConfidential ? "dark" : "light"}
                            />
                            <div className="space-y-2 mt-4">
                                <Skeleton className="h-10 w-full rounded-xl" />
                                <Skeleton className="h-10 w-full rounded-xl" />
                            </div>
                        </div>
                    ) : (
                        <>
                            <div className="flex flex-col items-start gap-2 sm:flex-row sm:justify-between sm:gap-3 pb-3 border-b border-general-border mb-3">
                                <h1 className="font-semibold text-lg leading-snug">
                                    {pageTitle}
                                </h1>
                                {hasTrackedDeposits ? (
                                    <ActivityStatusPill
                                        status={trackerPillStatus(
                                            visibleDeposits,
                                        )}
                                        className="shrink-0 rounded-full px-2.5"
                                    />
                                ) : (
                                    <span className="inline-flex items-center gap-1.5 rounded-full bg-general-orange-background-faded text-general-orange-foreground px-2.5 py-1 text-xs font-medium shrink-0">
                                        <Clock className="size-3.5" />
                                        {t("transfer.waitingForPayment")}
                                    </span>
                                )}
                            </div>

                            {kind === "confidential" && (
                                <DepositConfidentialSourceTabs
                                    value={confidentialOrigin}
                                    onChange={setConfidentialOrigin}
                                />
                            )}

                            <DepositTransferSummary
                                variant={
                                    kind === "public"
                                        ? "public"
                                        : "confidential"
                                }
                                sendTokenMeta={sendTokenMeta}
                                networkId={networkId}
                                treasuryDisplayName={treasuryDisplayName}
                                treasuryLogo={config?.metadata?.flagLogo}
                                isConfidentialTreasury={isConfidential}
                            />

                            {receiveCard ? (
                                <DepositReceiveCard
                                    tone={isConfidential ? "dark" : "light"}
                                    title={receiveCard.title}
                                    subtitle={receiveCard.subtitle}
                                    address={depositAddress}
                                    memo={bridgeMemo}
                                    addressLabel={receiveCard.addressLabel}
                                    preferPlainAddress={
                                        receiveCard.preferPlainAddress
                                    }
                                    centerIcon={receiveCard.centerIcon}
                                    qrLabel={receiveCard.qrLabel}
                                    notices={receiveCard.notices}
                                />
                            ) : (
                                <WarningMessage
                                    variant="banner"
                                    message={t("errors.addressUnavailable")}
                                />
                            )}
                            {hasTrackedDeposits ? (
                                <DepositTrackerPanel
                                    deposits={visibleDeposits}
                                    assetIcon={sendTokenMeta?.icon}
                                    assetName={sendTokenMeta?.symbol}
                                    theme={isConfidential ? "dark" : "light"}
                                />
                            ) : null}

                            {
                                <div className="space-y-2">
                                    <Button
                                        type="button"
                                        onClick={handlePayCta}
                                        className="w-full gap-2"
                                        data-testid={
                                            isConfidentialNearcomShare
                                                ? "deposit-pay-with-nearcom"
                                                : "deposit-pay-with-trezu"
                                        }
                                    >
                                        {isConfidentialNearcomShare ? (
                                            <img
                                                src={NEAR_COM_ICON}
                                                alt=""
                                                className="size-4 rounded"
                                            />
                                        ) : (
                                            <Zap className="size-4 fill-current" />
                                        )}
                                        {isConfidentialNearcomShare
                                            ? t("transfer.payWithNearcom")
                                            : t("transfer.payWithTrezu")}
                                    </Button>
                                    <Button
                                        type="button"
                                        variant="secondary"
                                        onClick={handleCopyLink}
                                        className="w-full gap-2"
                                        data-testid="deposit-copy-link"
                                    >
                                        <Link2 className="size-4" />
                                        {t("transfer.copyLink")}
                                    </Button>
                                </div>
                            }
                        </>
                    )}
                </PageCard>
            </div>

            {!isConfidentialNearcomShare && (
                <DepositPayTreasuryModal
                    open={showPicker}
                    onOpenChange={handlePickerOpenChange}
                    treasuries={treasuries}
                    excludeTreasuryId={recipientDaoId}
                    confidentialOnly={isConfidentialShare}
                    isLoading={Boolean(accountId) && isLoading}
                    onSelect={handleSelectPayerTreasury}
                />
            )}
        </PageComponentLayout>
    );
}
