"use client";

import {
    type ColumnDef,
    createColumnHelper,
    type ExpandedState,
    flexRender,
    getCoreRowModel,
    getExpandedRowModel,
    getPaginationRowModel,
    useReactTable,
} from "@tanstack/react-table";
import {
    ArrowRightLeft,
    ArrowUpRight,
    Check,
    ChevronDown,
    ChevronRight,
    Info,
    SearchX,
    Send,
    X,
} from "lucide-react";
import { useRouter } from "next/navigation";
import { useTranslations } from "next-intl";
import { Fragment, useEffect, useMemo, useState } from "react";
import { buildDepositDeepLink } from "@/app/(treasury)/[treasuryId]/dashboard/components/deposit/deposit-transfer-url";
import { Address } from "@/components/address";
import { AuthButton } from "@/components/auth-button";
import { Button } from "@/components/button";
import { EmptyState } from "@/components/empty-state";
import { FormattedDate } from "@/components/formatted-date";
import { HighlightedText } from "@/components/highlighted-text";
import { Pagination } from "@/components/pagination";
import {
    Table,
    TableBody,
    TableCell,
    TableHead,
    TableHeader,
    TableRow,
} from "@/components/table";
import { Tooltip } from "@/components/tooltip";
import { Checkbox } from "@/components/ui/checkbox";
import { ScrollArea, ScrollBar } from "@/components/ui/scroll-area";
import { Skeleton } from "@/components/ui/skeleton";
import { TooltipUser } from "@/components/user";
import { useProposalStatus } from "@/features/proposals/hooks/use-proposal-status";
import { useVoteActionSlots } from "@/features/proposals/hooks/use-vote-action-slots";
import {
    extractReceiptProposalData,
    resolveExecutionTimestamp,
} from "@/features/proposals/utils/receipt-utils";
import { useProposalTransaction, useSwapStatus } from "@/hooks/use-proposals";
import { useTreasury } from "@/hooks/use-treasury";
import type { TreasuryConfig } from "@/lib/api";
import {
    getApproversAndThreshold,
    getKindFromProposal,
} from "@/lib/config-utils";
import type { Proposal } from "@/lib/proposals-api";
import { cn } from "@/lib/utils";
import { useNear } from "@/stores/near-store";
import { useResponsiveSidebar } from "@/stores/sidebar-store";
import type { Policy } from "@/types/policy";
import { useProposalKindLabel } from "../hooks/use-proposal-kind-label";
import { useProposalsInsufficientBalance } from "../hooks/use-proposals-insufficient-balance";
import { extractConfidentialRequestData } from "../utils/proposal-extractors";
import { getProposalStatus, getProposalUIKind } from "../utils/proposal-utils";
import { pruneUnselectable } from "../utils/selection-utils";
import { ExpandedView } from "./expanded-view";
import { ProposalStatusPill } from "./proposal-status-pill";
import { ProposalTypeIcon } from "./proposal-type-icon";
import { TransactionCell } from "./transaction-cell";
import { VoteModal } from "./vote-modal";
import { VotingIndicator } from "./voting-indicator";

const columnHelper = createColumnHelper<Proposal>();

interface ProposalsTableProps {
    proposals: Proposal[];
    policy: Policy;
    config?: TreasuryConfig | null;
    withFilters?: boolean;
    /** Active requests search query — used to highlight matching text. */
    searchQuery?: string;
    pageIndex?: number;
    pageSize?: number;
    total?: number;
    onPageChange?: (page: number) => void;
    onSelectionChange?: (count: number) => void;
}

// Executed / Failed / Rejected rows show the vote transaction timestamp
// ("Executed 2 days ago"); until it resolves, or when NearBlocks has no
// match, they fall back to the standard status-based date.
function ProposalTimelineDate({
    proposal,
    policy,
    className,
}: {
    proposal: Proposal;
    policy: Policy;
    className?: string;
}) {
    const { treasuryId } = useTreasury();
    const status = useProposalStatus(proposal, policy);
    const isProposalExecuted = status === "Executed";
    const isResolvedByVote =
        isProposalExecuted || status === "Failed" || status === "Rejected";
    const depositAddress = extractReceiptProposalData(
        proposal,
        treasuryId,
    )?.depositAddress;
    // Moves to confidential settle via a confidential quote whose status only
    // carries the quote time — keep the on-chain execution date for those.
    const shouldUseSwapDate =
        isProposalExecuted &&
        !!depositAddress &&
        getProposalUIKind(proposal) !== "Move to Confidential";

    const {
        data: transaction,
        isLoading: isLoadingTransaction,
        isAwaitingTransaction,
    } = useProposalTransaction(
        treasuryId,
        proposal,
        policy,
        isResolvedByVote && !shouldUseSwapDate,
    );
    const { data: swapStatus, isLoading: isLoadingSwapStatus } = useSwapStatus(
        depositAddress || null,
        undefined,
        shouldUseSwapDate,
        treasuryId,
        proposal,
    );

    // Swap status is still loading. The row may already be settled, so hold
    // the date until we know which timestamp to show.
    if (!status) {
        return <Skeleton className="h-3.5 w-24" />;
    }

    if (!isResolvedByVote) {
        return (
            <FormattedDate
                proposal={proposal}
                policy={policy}
                relative
                className={className}
            />
        );
    }

    const { executedDate, isDateLoading } = resolveExecutionTimestamp({
        swapStatus,
        transaction,
        shouldUseSwapDate,
        isLoadingSwapStatus,
        isLoadingTransaction,
        isAwaitingTransaction,
    });
    if (isDateLoading) {
        return <Skeleton className="h-3.5 w-24" />;
    }

    if (!executedDate) {
        return (
            <FormattedDate
                proposal={proposal}
                policy={policy}
                relative
                className={className}
            />
        );
    }

    return (
        <FormattedDate
            proposal={proposal}
            policy={policy}
            date={executedDate}
            relative
            className={className}
        />
    );
}

export function ProposalsTable({
    proposals,
    policy,
    withFilters = false,
    searchQuery = "",
    pageIndex = 0,
    pageSize = 10,
    total = 0,
    onPageChange,
    onSelectionChange,
}: ProposalsTableProps) {
    const tT = useTranslations("requests.table");
    const tCommon = useTranslations("common");
    const getProposalKindLabel = useProposalKindLabel();
    const [rowSelection, setRowSelection] = useState<Record<string, boolean>>(
        {},
    );
    const [expanded, setExpanded] = useState<ExpandedState>({});
    const { accountId } = useNear();
    const { treasuryId, isConfidential } = useTreasury();
    const { isMobile } = useResponsiveSidebar();
    const router = useRouter();
    // Global action.approve / action.reject pause all requests — disable bulk
    // CTAs instead of opening the vote modal only to show the warning.
    const { approve: approveSlot, reject: rejectSlot } = useVoteActionSlots();
    const columns = useMemo<ColumnDef<Proposal, any>[]>(
        () => [
            columnHelper.display({
                id: "select",
                header: ({ table }) => {
                    // Only show header checkbox if at least one row can be selected
                    const hasSelectableRows = table
                        .getRowModel()
                        .rows.some((row) => row.getCanSelect());

                    if (!hasSelectableRows) {
                        return null;
                    }

                    return (
                        <Checkbox
                            checked={
                                table.getIsAllPageRowsSelected() ||
                                (table.getIsSomePageRowsSelected() &&
                                    "indeterminate")
                            }
                            onCheckedChange={(value) =>
                                table.toggleAllPageRowsSelected(!!value)
                            }
                            aria-label={tT("selectAll")}
                        />
                    );
                },
                cell: ({ row }) => {
                    const proposal = row.original;
                    const proposalKind =
                        getKindFromProposal(proposal.kind) ?? "call";
                    const { approverAccounts } = getApproversAndThreshold(
                        policy,
                        accountId ?? "",
                        proposalKind,
                        false,
                    );
                    const proposalStatus = getProposalStatus(proposal, policy);
                    const isVoted = Object.keys(proposal.votes).includes(
                        accountId ?? "",
                    );
                    const canVote =
                        approverAccounts.includes(accountId ?? "") &&
                        accountId &&
                        treasuryId;
                    const isPending = proposalStatus === "Pending";

                    if (isVoted || !canVote || !isPending) {
                        const content = !isPending
                            ? tT("notPending")
                            : !canVote
                              ? tT("noPermissionVote")
                              : isVoted
                                ? tT("alreadyVoted")
                                : "";

                        return (
                            <Tooltip content={content}>
                                <Checkbox
                                    checked={row.getIsSelected()}
                                    disabled={true}
                                    onCheckedChange={(value) =>
                                        row.toggleSelected(!!value)
                                    }
                                />
                            </Tooltip>
                        );
                    }

                    return (
                        <Checkbox
                            checked={row.getIsSelected()}
                            onCheckedChange={(value) =>
                                row.toggleSelected(!!value)
                            }
                            aria-label={tT("selectRow")}
                        />
                    );
                },
                enableSorting: false,
                enableHiding: false,
            }),
            columnHelper.accessor("id", {
                header: () => (
                    <span className="text-xs font-medium uppercase text-muted-foreground">
                        {tT("request")}
                    </span>
                ),
                cell: (info) => {
                    const proposal = info.row.original;
                    const kind = getProposalUIKind(proposal);
                    const title: string =
                        kind === "Confidential Request"
                            ? extractConfidentialRequestData(
                                  proposal,
                                  treasuryId,
                              ).title
                            : getProposalKindLabel(kind);
                    return (
                        <div className="flex items-center gap-5 max-w-[400px] truncate">
                            <span className="text-sm text-muted-foreground w-6 shrink-0 font-semibold">
                                #
                                <HighlightedText
                                    text={String(proposal.id)}
                                    query={searchQuery}
                                />
                            </span>
                            <ProposalTypeIcon
                                proposal={proposal}
                                treasuryId={treasuryId}
                            />
                            <div className="flex flex-col items-start">
                                <div className="flex items-center gap-2">
                                    <HighlightedText
                                        text={title}
                                        query={searchQuery}
                                        className="text-sm font-medium"
                                    />
                                </div>
                                <ProposalTimelineDate
                                    proposal={proposal}
                                    policy={policy}
                                    className="text-xs text-muted-foreground"
                                />
                            </div>
                        </div>
                    );
                },
            }),
            columnHelper.display({
                id: "transaction",
                header: () => (
                    <span className="text-xs font-medium uppercase text-muted-foreground">
                        {tT("transaction")}
                    </span>
                ),
                cell: ({ row }) => (
                    <div className="max-w-[300px] truncate">
                        <TransactionCell proposal={row.original} />
                    </div>
                ),
            }),
            columnHelper.accessor("proposer", {
                header: () => (
                    <span className="text-xs font-medium uppercase text-muted-foreground">
                        {tT("requester")}
                    </span>
                ),
                cell: (info) => {
                    const value = info.getValue();
                    return (
                        <TooltipUser accountId={value}>
                            <Address address={value} />
                        </TooltipUser>
                    );
                },
            }),
            columnHelper.display({
                id: "voting",
                header: () => (
                    <div className="flex items-center gap-2">
                        <span className="text-xs font-medium uppercase text-muted-foreground">
                            {tT("voting")}
                        </span>
                        <Tooltip content={tT("votingTooltip")}>
                            <Info className="size-4 text-muted-foreground" />
                        </Tooltip>
                    </div>
                ),
                cell: ({ row }) => (
                    <VotingIndicator proposal={row.original} policy={policy} />
                ),
            }),
            columnHelper.accessor("status", {
                header: () => (
                    <span className="text-xs font-medium uppercase text-muted-foreground">
                        {tT("status")}
                    </span>
                ),
                cell: (info) => (
                    <ProposalStatusPill
                        proposal={info.row.original}
                        policy={policy}
                    />
                ),
            }),
            columnHelper.display({
                id: "expand",
                cell: ({ row }) => (
                    <Button
                        variant="ghost"
                        size="sm"
                        onClick={() => {
                            if (isMobile) {
                                router.push(
                                    `/${treasuryId}/requests/${row.original.id}`,
                                );
                            } else {
                                row.toggleExpanded();
                            }
                        }}
                        className="h-8 w-8 p-0"
                    >
                        {!isMobile && row.getIsExpanded() ? (
                            <ChevronDown className="h-4 w-4 text-muted-foreground" />
                        ) : (
                            <ChevronRight className="h-4 w-4 text-muted-foreground" />
                        )}
                    </Button>
                ),
            }),
        ],
        [
            policy,
            accountId,
            treasuryId,
            isMobile,
            router,
            searchQuery,
            getProposalKindLabel,
            tT,
        ],
    );

    const canSelectProposal = (proposal: Proposal) => {
        const { approverAccounts } = getApproversAndThreshold(
            policy,
            accountId ?? "",
            proposal.kind,
            false,
        );
        const isVoted = Object.keys(proposal.votes).includes(accountId ?? "");
        const proposalStatus = getProposalStatus(proposal, policy);
        return (
            approverAccounts.includes(accountId ?? "") &&
            !isVoted &&
            !!accountId &&
            !!treasuryId &&
            proposal.status === "InProgress" &&
            proposalStatus !== "Expired"
        );
    };

    // enableRowSelection only gates new clicks. When a refetch shows that a
    // ticked request can no longer take our vote (voted elsewhere, closed by
    // another member, expired), drop it so the bulk vote doesn't include an
    // action that would revert the whole batch.
    // biome-ignore lint/correctness/useExhaustiveDependencies: canSelectProposal is derived from the deps listed here
    useEffect(() => {
        setRowSelection((prev) =>
            pruneUnselectable(prev, proposals, canSelectProposal),
        );
    }, [proposals, policy, accountId, treasuryId]);

    const table = useReactTable({
        data: proposals,
        columns,
        state: {
            rowSelection,
            expanded,
            pagination: {
                pageIndex,
                pageSize,
            },
        },
        getPaginationRowModel: getPaginationRowModel(),
        onRowSelectionChange: setRowSelection,
        onExpandedChange: setExpanded,
        getCoreRowModel: getCoreRowModel(),
        getExpandedRowModel: getExpandedRowModel(),
        getRowId: (row) => row.id.toString(),
        manualPagination: true,
        enableRowSelection: (row) => canSelectProposal(row.original),
    });

    const [isVoteModalOpen, setIsVoteModalOpen] = useState(false);
    const [voteInfo, setVoteInfo] = useState<{
        vote: "Approve" | "Reject" | "Remove";
        proposals: Proposal[];
        insufficientBalanceIds?: number[];
    }>({ vote: "Approve", proposals: [] });

    // Notify parent when selection changes
    const selectedRows = table.getFilteredSelectedRowModel().rows;
    useEffect(() => {
        const selectedCount = selectedRows.length;
        onSelectionChange?.(selectedCount);
    }, [selectedRows.length, onSelectionChange]);

    const { insufficientBalanceIds } = useProposalsInsufficientBalance(
        proposals,
        treasuryId,
    );

    if ((proposals.length === 0 && pageIndex === 0) || total === 0) {
        return withFilters ? (
            <div className="flex flex-col items-center justify-center py-8 gap-4">
                <EmptyState
                    icon={SearchX}
                    title=""
                    description={tT("noResults")}
                />
            </div>
        ) : (
            <div className="flex flex-col items-center justify-center py-8 gap-4">
                <EmptyState
                    icon={Send}
                    title={tT("allCaughtUp")}
                    description={tT("noPending")}
                    className="pb-0"
                />
                <div className="flex gap-4 w-full max-w-[300px] min-w-0 pb-12">
                    <AuthButton
                        permissionKind="transfer"
                        onClick={() => router.push(`/${treasuryId}/payments`)}
                        permissionAction="AddProposal"
                        className="gap-1 w-full shrink"
                    >
                        <ArrowUpRight className="size-3.5" /> {tT("send")}
                    </AuthButton>
                    <AuthButton
                        permissionKind="call"
                        onClick={() => router.push(`/${treasuryId}/exchange`)}
                        permissionAction="AddProposal"
                        className="gap-1 w-full shrink"
                    >
                        <ArrowRightLeft className="size-3.5" /> {tT("exchange")}
                    </AuthButton>
                </div>
            </div>
        );
    }

    const totalPages = Math.ceil(total / pageSize);
    const tableRows = table.getRowModel().rows;
    const lastRowId =
        tableRows.length > 0 ? tableRows[tableRows.length - 1].id : null;
    const isLastRowExpanded =
        tableRows.length > 0 && tableRows[tableRows.length - 1].getIsExpanded();
    const shouldApplyContainerBottomPadding =
        totalPages > 1 && (Boolean(onPageChange) || !isLastRowExpanded);
    const selectedCount = table.getFilteredSelectedRowModel().rows.length;
    const selectedProposals = table
        .getFilteredSelectedRowModel()
        .rows.map((row) => row.original);

    const selectedInsufficientIds = selectedProposals
        .map((p) => p.id)
        .filter((id) => insufficientBalanceIds.has(id));

    const allSelectedHaveInsufficientBalance =
        selectedCount > 0 && selectedInsufficientIds.length === selectedCount;

    const handleBulkVote = async (vote: "Approve" | "Reject") => {
        if (!treasuryId || !accountId) return;

        setVoteInfo({
            vote,
            proposals: selectedProposals,
            insufficientBalanceIds:
                vote === "Approve" ? selectedInsufficientIds : undefined,
        });
        setIsVoteModalOpen(true);
    };

    return (
        <>
            <div
                className={cn(
                    "flex flex-col",
                    shouldApplyContainerBottomPadding && "pb-3",
                )}
            >
                {selectedCount > 0 && (
                    <div className="flex md:text-base text-sm items-center justify-between py-3.5 px-5 border-b">
                        <span className="font-semibold">
                            {tT("requestsSelected", { count: selectedCount })}
                        </span>
                        <div className="flex items-center gap-2">
                            <Button
                                variant="secondary"
                                onClick={() => handleBulkVote("Reject")}
                                disabled={rejectSlot.blocked}
                                tooltipContent={rejectSlot.blockedTooltip}
                            >
                                <X className="h-4 w-4" />
                                {tCommon("reject")}
                            </Button>

                            <Button
                                variant="default"
                                tooltipContent={
                                    approveSlot.blockedTooltip ??
                                    (allSelectedHaveInsufficientBalance
                                        ? tT("bulkApproveDisabled")
                                        : undefined)
                                }
                                onClick={() => handleBulkVote("Approve")}
                                disabled={
                                    allSelectedHaveInsufficientBalance ||
                                    approveSlot.blocked
                                }
                            >
                                <Check className="h-4 w-4" />
                                {tCommon("approve")}
                            </Button>
                        </div>
                    </div>
                )}

                <ScrollArea className="grid">
                    <Table>
                        <TableHeader>
                            {table.getHeaderGroups().map((headerGroup) => (
                                <TableRow
                                    key={headerGroup.id}
                                    className="hover:bg-transparent"
                                >
                                    {headerGroup.headers.map((header) => (
                                        <TableHead key={header.id}>
                                            {header.isPlaceholder
                                                ? null
                                                : flexRender(
                                                      header.column.columnDef
                                                          .header,
                                                      header.getContext(),
                                                  )}
                                        </TableHead>
                                    ))}
                                </TableRow>
                            ))}
                        </TableHeader>
                        <TableBody>
                            {tableRows.map((row) => (
                                <Fragment key={row.id}>
                                    <TableRow
                                        data-state={
                                            row.getIsSelected() && "selected"
                                        }
                                        onClick={(e) => {
                                            const target =
                                                e.target as HTMLElement;
                                            if (
                                                target.closest("button") ||
                                                target.closest(
                                                    '[role="checkbox"]',
                                                ) ||
                                                target.tagName === "INPUT"
                                            ) {
                                                return;
                                            }
                                            if (isMobile) {
                                                router.push(
                                                    `/${treasuryId}/requests/${row.original.id}`,
                                                );
                                            } else {
                                                row.toggleExpanded();
                                            }
                                        }}
                                        className="cursor-pointer"
                                    >
                                        {row.getVisibleCells().map((cell) => (
                                            <TableCell key={cell.id}>
                                                {flexRender(
                                                    cell.column.columnDef.cell,
                                                    cell.getContext(),
                                                )}
                                            </TableCell>
                                        ))}
                                    </TableRow>
                                    {row.getIsExpanded() && (
                                        <TableRow>
                                            <TableCell
                                                colSpan={
                                                    row.getVisibleCells().length
                                                }
                                                className={cn(
                                                    "p-4 bg-general-tertiary",
                                                    !shouldApplyContainerBottomPadding &&
                                                        row.id === lastRowId &&
                                                        "rounded-b-xl",
                                                )}
                                            >
                                                <ExpandedView
                                                    proposal={row.original}
                                                    policy={policy}
                                                    onVote={(vote) => {
                                                        setVoteInfo({
                                                            vote,
                                                            proposals: [
                                                                row.original,
                                                            ],
                                                        });
                                                        setIsVoteModalOpen(
                                                            true,
                                                        );
                                                    }}
                                                    onDeposit={(
                                                        tokenSymbol,
                                                        tokenNetwork,
                                                    ) => {
                                                        router.push(
                                                            buildDepositDeepLink(
                                                                treasuryId!,
                                                                isConfidential
                                                                    ? null
                                                                    : {
                                                                          token: tokenSymbol,
                                                                          network:
                                                                              tokenNetwork,
                                                                      },
                                                            ),
                                                        );
                                                    }}
                                                />
                                            </TableCell>
                                        </TableRow>
                                    )}
                                </Fragment>
                            ))}
                        </TableBody>
                    </Table>
                    <ScrollBar orientation="horizontal" />
                </ScrollArea>

                {onPageChange && totalPages > 1 && (
                    <div className="p-3 pb-0">
                        <Pagination
                            pageIndex={pageIndex}
                            totalPages={totalPages}
                            onPageChange={onPageChange}
                        />
                    </div>
                )}
            </div>
            <VoteModal
                isOpen={isVoteModalOpen}
                onClose={() => setIsVoteModalOpen(false)}
                onSuccess={() => {
                    table.setRowSelection({});
                    onSelectionChange?.(0);
                }}
                proposals={voteInfo.proposals}
                vote={voteInfo.vote}
                insufficientBalanceProposalIds={voteInfo.insufficientBalanceIds}
            />
        </>
    );
}
