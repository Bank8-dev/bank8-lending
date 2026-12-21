# Bank8:Lending - README

[![License: Apache 2.0](https://img.shields.io/badge/License-Apache_2.0-blue.svg)](../../LICENSE)
[![Docs](https://img.shields.io/badge/docs/read-3aa757.svg)](https://bank8.dev/docs/services/lending)
[![Website](https://img.shields.io/badge/website-bank8.dev-1a73e8.svg)](https://bank8.dev)

Lending as a product line: loan products with versioned, simulatable
amortization templates, origination, disbursement, repayment with
rule-driven allocation, daily accrual, delinquency and collections,
restructure, and write-off - every money movement posted through
Bank8:Ledger, never bookkeeping balances of its own.

## Summary

Bank8:Lending is a service owning the `lending` schema in the bank8
vertical database. A loan is a contract plus a `ledger.accounts` row
(`tside = 'ASSET'`); Lending owns what is owed, when, and what happens
when it is not paid, while the ledger owns the position. Disbursement,
repayment, fees, accrual, and write-off are all ledger posting batches
submitted through the public posting API.

The borrowing-base credit-line API binds each line to the bank's internal
line-of-credit account and the customer's verified repayment account. The
nightly sweep is scheduled through Sentin8:Cron, followed by a nightly
certificate that issues each active line's daily limit. The sweep takes
only from the sources the customer enabled: a line with no enabled source
is never debited. A customer can read the latest repayment date, amount and
safe outcome without seeing internal ledger details or backend account
identifiers.

## Motivation

A core ledger can hold a loan-shaped account, but a bank needs the
*lending business*: an application funnel, a contract with a term and a
schedule, an arrears process, and a way to write a loan off. Those are
state machines and rules, not balances.

Two design choices carry the service:

1. **Amortization is data.** A repayment schedule comes from a
   versioned, simulatable template, so a new interest method or
   day-count convention is a product operation rather than an
   engineering release, and the bank can preview a schedule before a
   customer sees one.
2. **Lending never touches balances.** Every movement re-enters the
   ledger's posting pipeline, so loan money obeys exactly the same
   invariants as any other transfer - balanced, idempotent, audited,
   tenant-isolated, and visible to the book of account for free.

## Architecture & High-Level Design

```mermaid
graph TD
    subgraph platform["Sentin8 platform"]
        BUS["Sentin8:Bus"]
        CRON["Sentin8:Cron"]
        FLOW["Sentin8:Flow"]
        FUNC["Sentin8:Func"]
        STAT["Sentin8:Stat"]
        AUTH["Sentin8:Auth"]
    end
    subgraph vertical["bank8 vertical"]
        LND["Bank8:Lending<br/>(API + embedded cycle worker)"]
        LEDGER["Bank8:Ledger"]
        ACC["Bank8:Accounting"]
        RSK["Bank8:Risk"]
        CMP["Bank8:Compliance"]
        PG[("bank8 database<br/>schema lending")]
    end
    subgraph clients
        BFF["Sentin8:BFF /proxy/lending/*"]
        ET["apps/eteller (loan officer, collections)"]
        EB["apps/ebank (borrower)"]
    end
    ET --> BFF -->|"staff tokens /v1/*"| LND
    EB --> BFF -->|"customer tokens /v1/*"| LND
    LND <-->|"verify tokens / certificate identity"| AUTH
    LND -->|"posting batches (public API)"| LEDGER
    LEDGER -->|"account/balance reads (public API)"| LND
    CRON -->|"cycle trigger (M2M)"| LND
    LND -->|"workflows"| FLOW
    LND -->|"scheduled_event hook"| FUNC
    LND -->|"loan events"| BUS
    BUS -->|"delinquency"| RSK
    BUS -->|"delinquency"| CMP
    BUS -->|"posting projections"| ACC
    LND -->|"telemetry"| STAT
    LND <-->|"schema lending"| PG
```

## Key Traits and Data Structures

- `LoanProduct` / `LoanProductVersion` - the product definition (term
  bounds, interest method, day-count, allocation order, fees). A loan
  pins its opening version.
- `ScheduleTemplate` / `ScheduleTemplateVersion` - a versioned,
  simulatable amortization definition; preview writes nothing.
- `LoanApplication` - origination state machine, draft to decision.
- `Loan` - the contract: ledger account binding, commitment,
  disbursed principal, term, status, schedule revision.
- `LoanSchedule` / `LoanSchedulePeriod` - the revisioned repayment plan
  with per-period principal/interest/fee split and paid state.
- `LoanTransaction` - a movement with its `ledger_posting_id` and
  idempotency key.
- `Allocation` - how a repayment split across penalty, fee, interest,
  and principal - persisted so the split is explainable afterwards.
- `DelinquencyState` / `DelinquencyAction` - ageing state and pause.
- `PositionSnapshot` / `PriceSnapshot` - what a securities line reads its
  collateral from (BRD-9): the units held and what one unit is worth, composed
  into a reading by `position_feed::value_position`. The reading carries the
  OLDER of the two observation times, so a stale price or a stale position
  makes the valuation stale and the certificate refuses it as it refuses any
  other stale reading.

## Rationale, Trade-offs, and Alternatives

- **The bank's day is the ledger's business date.** The certificate's
  `as_of`, the nightly certificate day and the sweep's claim day come from
  `GET /v1/business-date`, so advancing the bank's day moves the whole
  credit calendar with no second clock in this service. Reading freshness
  stays the reading's real age.
- **The arranged facility is the hold's backing.** The engine publishes the
  line's headroom (`limit - drawn`) on the customer's repayment account, so
  the switch's hold is backed by the line's credit rather than the
  customer's cash; the ledger's hold arithmetic stays one rule.

- **Data-driven amortization.** A compiled-in set of amortization
  methods becomes a change request the moment the bank invents product
  fourteen. Versioned, simulatable templates keep the type space open
  and keep existing loans on their opening terms.
- **Posting, not bookkeeping.** Lending could hold its own loan
  balances and reconcile later; it does not, because a parallel balance
  is a second source of truth. Posting to the ledger makes every loan
  movement auditable through the same journal as everything else and
  gives Accounting and Risk the data for free.
- **Guards before money.** Every transition (open, disburse, repay,
  restructure, write off) is guarded by its state machine and audited
  before a posting is built, so an invalid transition fails closed
  rather than creating a compensating mess.
- **Compensating reversal on partial failure.** If the ledger accepts a
  movement and the local commit then fails, Lending issues a reversing
  posting and alerts - it never leaves the contract and the position
  disagreeing.

See `DESIGN.md` for the wire-level detail (including the normative
posting mapping) and `BUSINESS.md` for the business capabilities.

---

**Architecture & Design:** bank8:lending and its underlying concepts were designed by [Hamid Jahanzad](https://www.linkedin.com/in/hamidjahanzad/).
