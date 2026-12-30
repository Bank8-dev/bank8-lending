# Bank8:Lending - Detailed Design Document

## 1. Scope & Context

Bank8:Lending owns: the `lending` schema (schema-per-service - domain
tables + `lending.outbox` / `lending.audit_journal` producer tables),
lending products, versioned schedule templates, origination,
disbursement, repayment allocation, the accrual and due cycle, the
delinquency ladder and collections queue, restructure and write-off,
collateral and guarantors, and the `bank8:lending:*` event family.

It does NOT own: money movement or balances (Bank8:Ledger), payment
orchestration (Bank8:Payments), the book of account (Bank8:Accounting),
prudential measurement (Bank8:Risk), AML detection (Bank8:Compliance),
tenant-authored hooks (Sentin8:Func), schedule timing (Sentin8:Cron), or
document bytes (Sentin8:Storage).

A loan **is** a `ledger.accounts` row (`tside = 'ASSET'`). Lending owns
the *contract* - what is owed, when, and what happens when it is not
paid - and the ledger owns the *position*.

```mermaid
graph TD
    subgraph platform["Sentin8 platform"]
        AUTH["Sentin8:Auth"]
        BUS["Sentin8:Bus"]
        CRON["Sentin8:Cron"]
        FLOW["Sentin8:Flow"]
        FUNC["Sentin8:Func"]
        STAT["Sentin8:Stat"]
    end
    subgraph vertical["bank8 vertical"]
        LND["Bank8:Lending<br/>(API + embedded cycle worker)"]
        LEDGER["Bank8:Ledger"]
        ACC["Bank8:Accounting"]
        RSK["Bank8:Risk"]
        CMP["Bank8:Compliance"]
        PG[("bank8 database")]
    end
    LND -->|"posting batches (public API)"| LEDGER
    LEDGER -->|"account + balance reads (public API)"| LND
    CRON -->|"internal cycle trigger"| LND
    LND -->|"workflows"| FLOW
    LND -->|"scheduled_event hook"| FUNC
    LND -->|"loan events"| BUS
    BUS -->|"delinquency"| RSK
    BUS -->|"delinquency"| CMP
    BUS -->|"posting projections"| ACC
    LND -->|"telemetry"| STAT
    LND <-->|"schema lending"| PG
```

## 2. Runtime Architecture

Boot is shell-owned. `build_state` adds wiring and spawns the
**embedded cycle worker** - a Bus SSE consumer that reacts to cycle
events from Sentin8:Cron and drives accrual, due marking, and the
delinquency ladder.

```mermaid
graph TD
    subgraph shell["sentin8-shell boot"]
        POOL["capped PgPool"]
        ENG["Shield engine boot_full"]
        RELAY["outbox relay"]
        JP["journal pusher"]
    end
    subgraph state["build_state"]
        CFG["LendingConfig + m2m source"]
        LED["LedgerClient (bank8::ledger)"]
        FLW["FlowClient"]
        AS["AppState"]
    end
    subgraph tasks["service-spawned tasks"]
        CW["cycle worker<br/>SSE consume cycle events"]
    end
    POOL --> AS
    LED --> AS
    AS --> CW
```

**Money movement is always a ledger call.** Lending builds a posting
batch and submits it to `POST /v1/postings`. It never writes
`ledger.*`; it holds no grant on that schema.

### 2.1 Posting mapping (normative)

The ledger classifies an instruction by its **type**, not by
arithmetic: `debits_source()` (`bank8-ledger/src/handlers/postings.rs`)
treats `WITHDRAWAL | FEE_APPLICATION | TRANSFER_OUT | REVERSAL_DEBIT |
ADJUSTMENT_DEBIT` as debit-direction, and the balance update applies
`debit -= amount`, `credit += amount`. On an **asset** (loan) account a
credit therefore *increases* the outstanding debt. The mapping below is
the only correct one and must not be inverted:

| Business event | Batch legs | Effect |
|---|---|---|
| Disburse | `WITHDRAWAL`: customer DDA → loan account | DDA down, loan debt up |
| Principal repayment | `WITHDRAWAL`: customer DDA → loan account | DDA down, loan debt down |
| Interest repayment | `WITHDRAWAL`: customer DDA → *Interest Received* internal acct | DDA down, income up |
| Fee at disbursement | `WITHDRAWAL`: loan account → *Upfront Fee Income* | Debt up, income up |
| Accrual (daily) | `ACCRUAL`: loan account at address `ACCRUED` | Accrual bucket up, debt unchanged |
| Interest application | `TRANSFER_OUT`: loan `ACCRUED` → loan `DEFAULT` | Accrual bucket down, debt up |
| Overpayment refund | `WITHDRAWAL`: loan account → customer DDA | Debt reduced to credit, cash out |
| Write-off | `WITHDRAWAL`: loan account → *Principal Write-off* / *Interest Write-off* | Debt down, loss recognised |

Accrual and application require **address-scoped instructions**
(``); until that lands, accrual is recorded in
`loan_accruals` and applied at cycle end as a single interest repayment.

```mermaid
sequenceDiagram
    participant O as officer/app
    participant L as Bank8:Lending
    participant F as Sentin8:Flow
    participant G as Bank8:Ledger
    participant B as Sentin8:Bus
    O->>L: POST /v1/loans/{id}/disburse
    L->>L: guard (opened, not disbursed, within commitment)
    L->>F: create workflow (correlation = loan id)
    F->>L: POST /v1/internal/steps/execute (M2M)
    L->>G: POST /v1/postings (WITHDRAWAL DDA → loan)
    G-->>L: posting id
    L->>L: loan_transactions + status + guarded transition
    L->>B: lending:loan:disbursed (lending.outbox)
    L-->>O: disbursed
```

## 3. Data Model

```mermaid
erDiagram
    LOAN_PRODUCT ||--o{ LOAN_PRODUCT_VERSION : "versions"
    SCHEDULE_TEMPLATE ||--o{ SCHEDULE_TEMPLATE_VERSION : "versions"
    LOAN_PRODUCT_VERSION }o--|| SCHEDULE_TEMPLATE_VERSION : "uses"
    LOAN_APPLICATION ||--o| LOAN : "becomes"
    LOAN ||--|{ LOAN_SCHEDULE : "revisioned by"
    LOAN_SCHEDULE ||--|{ LOAN_SCHEDULE_PERIOD : "contains"
    LOAN ||--o{ LOAN_TRANSACTION : "records"
    LOAN ||--o{ LOAN_ACCRUAL : "accrues"
    LOAN ||--o{ DELINQUENCY_STATE : "ages into"
    LOAN ||--o{ RESTRUCTURE : "restructured by"
    LOAN ||--o{ COLLATERAL : "secured by"
    LOAN ||--o{ GUARANTOR : "guaranteed by"
    CREDIT_LINE ||--o{ CREDIT_COLLATERAL_LINK : "reads"
    CREDIT_COLLATERAL_LINK ||--o{ CREDIT_COLLATERAL_VALUATION : "receives"
    CREDIT_LINE ||--o{ BORROWING_BASE_CERTIFICATE : "is limited by"
    CREDIT_LINE ||--o{ CREDIT_DECISION : "is decided on"
    CREDIT_LINE ||--o{ CREDIT_SWEEP_SETTING : "is repaid by"
    CREDIT_LINE ||--o{ CREDIT_SWEEP_RUN : "runs"

    LOAN {
        uuid id PK
        uuid env_id
        uuid ledger_account_id
        uuid customer_id
        uuid product_version_id
        numeric principal_disbursed
        numeric commitment
        date start_date
        date maturity_date
        text status
        int schedule_revision
    }
    LOAN_SCHEDULE_PERIOD {
        uuid id PK
        uuid schedule_id FK
        int period_no
        date due_date
        numeric principal_due
        numeric interest_due
        numeric fee_due
        numeric principal_paid
        numeric interest_paid
        numeric fee_paid
        text status
    }
    LOAN_TRANSACTION {
        uuid id PK
        uuid loan_id FK
        text kind
        numeric amount
        text denomination
        uuid ledger_posting_id
        text idempotency_key
        date value_date
    }
```

| Table | Purpose | RLS tier |
|---|---|---|
| `loan_products` / `loan_product_versions` | Lending product definitions, versioned; a loan pins its opening version | env |
| `schedule_templates` / `schedule_template_versions` | Versioned, simulatable amortization definitions (the WASM-referencable unit) | env |
| `loan_applications` | Origination state machine (`draft`, `submitted`, `approved`, `rejected`) | env |
| `loans` | The contract: ledger account binding, commitment, principal, term, status, schedule revision | holder + env |
| `loan_schedules` / `loan_schedule_periods` | Revisioned schedules and their per-period principal/interest/fee split and paid state | holder + env |
| `loan_transactions` | Every movement with its ledger posting id and idempotency key | holder + env |
| `loan_accruals` | Per (loan, date) accrual records | env |
| `payment_allocations` | How each repayment split across penalty/fee/interest/principal | holder + env |
| `delinquency_state` / `delinquency_actions` | Current ageing state and pause/restore actions | env |
| `restructures` | Reschedule and re-age records with the superseded revision | holder + env |
| `write_offs` | Write-off and charge-off records with the posting id | holder + env |
| `collateral` / `guarantors` | Security with valuation and coverage; a collateral row carries `refresh_source` (manual / feed) and `lien_registration` (`not_applicable` / `pending` / `registered` / `released`, forward-only, with the registry reference) | holder + env |
| `rate_changes` | Floating-rate repricing events | env |
| `lending.outbox` / `lending.audit_journal` | Producer tables | FORCE |

**Borrowing base** (the collateral-driven credit decisioning subdomain;
the layering has one answer per layer - the ledger derives substrate
availability for its `line_of_credit` product, THIS subdomain computes the
collateral-driven daily certificate, the facility draw/repay stays the
lending contract):

| Table | Purpose | RLS tier |
|---|---|---|
| `credit_lines` | One collateral-backed line per customer (`UNIQUE (env_id, customer_id)`), binding the card instrument, the denomination and the ledger account that funds it: holds on that account are the line's held amount, and a draw posts from it | holder + env |
| `credit_collateral_links` | WHERE a line reads collateral: a position-scope or property reference (`UNIQUE (line_id, source_kind, source_ref)`); distinct from the per-loan `collateral` registry. A property link carries the registered charge: `lien_registration` (`not_applicable`/`pending`/`registered`/`released`) and `lien_registry_ref` | holder + env |
| `credit_collateral_valuations` | Immutable feed readings; `confidence_low` carries the low end of a confidence interval when a feed provides one - underwriting never rides the point estimate | holder + env |
| `credit_ltv_policies` | The authored LTV ladder as versioned data (`draft`/`active`/`deprecated`); the VALUES are the operator's product decision, never bank8 defaults | env |
| `borrowing_base_certificates` | One per (line, day): the day's limit, immutable after issue (`UNIQUE (line_id, as_of)`) - intraday collateral swings never re-price a settled day | holder + env |
| `credit_decisions` | Every JIT decision with its certificate provenance, outcome, tranche and latency (`UNIQUE (line_id, external_ref)` for callback idempotency) | holder + env |
| `credit_line_adjustments` | Band transitions (`warning`/`restriction`/`margin_call`/`freeze`/`lifted`) as history, never mutable current-state | env |
| `credit_sweep_settings` | Which places may repay a line (copied from the catalog on open, each as the catalog declares it); WHICH one pays is chosen by rate, not by a fixed order - see "The sweep chooses by yield" | holder + env |
| `credit_sweep_runs` | One sweep execution per (line, day), idempotent; claimed `running` at zero and closed with the outcome and the amount that moved | env |

**Schema evolution is additive and idempotent.** `CREATE TABLE IF NOT EXISTS`
is a no-op on a database that already carries the table, so a column or a
widened CHECK added to a CREATE body never reaches an existing deployment.
Every such change also lands as an idempotent `ALTER ... ADD COLUMN IF NOT
EXISTS` (or a drop-and-re-add of the constraint guarded by `EXISTS`, for a
widened vocabulary) beside the CREATE, so re-running `sql/init.sql` converges
an existing schema. The `credit_lines` account bindings are nullable in that
evolution: a line written before the binding existed is unbound, and the
readers treat it as having no repayment account, which takes nothing from a
sweep rather than guessing a place.

**Capture and the draw.** An approved decision reserves; it does not
move money. When the acquirer settles the purchase, the authorization
switch captures it (`bank8-payments`, which settles the ledger hold) and
lending turns the approved decision into a draw, through
`POST /v1/authorisations/{id}/capture`.

**A property counts as EQUITY, not as its price.** A reading for a property
carries the amount already secured against it - the first mortgage and any
other charge already registered - and the certificate lends against what is
left. The arithmetic is the documented one: the class value is counted at
its LTV and the prior charges are then taken off that class's lendable
amount, floored at zero. A $1,000,000 home at a 0.75 class LTV with a
$550,000 first mortgage lends `1,000,000 * 0.75 - 550,000 = 200,000`, never
`750,000`: a second charge sits BEHIND the first, so the first lender is
paid before this line is. The ceiling still applies to the gross collateral
value, because the ceiling exists to stop correlated classes being added
together, not to re-price the security. A securities reading carries a zero
encumbrance and its arithmetic is unchanged. The prior-charge figure is part
of the reading, so it ages exactly like the value it is deducted from: a
stale reading contributes nothing, and an unconfirmed mortgage balance is
not assumed to be zero - a property reading with no encumbrance supplied
counts as unencumbered, which is the same posture as a value with no
confidence band (the reading is what the feed said).

**Collateral readings from positions and prices.** A
securities-backed line reads its collateral from a POSITION and a PRICE,
never from a number a person typed. The feed reports the units held and
what one unit is worth; `POST /v1/internal/collateral/position-readings`
composes the reading (`position_feed::value_position`: value is units * price,
rounded to cents) and lands one immutable reading per matching securities
link, with a `readinglanded` event carrying its source. A negative unit
count or a negative price is a feed defect and is refused (422), as is a
position and a price for different instruments.

**A reading is only as fresh as the OLDER of its two inputs.** The
observation time the reading carries is `min(position.observed_at,
price.observed_at)`, so a position counted at a stale price is a stale
valuation and a price applied to a stale position is a stale valuation. The
certificate's existing staleness rule then refuses a stale reading exactly as
it refuses any other - it contributes zero, never the last value. A price
alone cannot value a whole portfolio: a link whose `source_ref` is a bare
scope (`portfolio:alice`) is skipped and reported, while a link that names
the symbol directly (`AAPL`) or ends with it (`portfolio:alice:AAPL`) takes
the reading. The symbol match is case-insensitive because a feed's casing is
not a contract. A price of zero is a real market state and lands a worthless
reading, not a refusal.

**The registered charge.** A property reading backs a secured line
only while the second charge that secures it is registered. The charge lives on
the property's collateral link: `lien_registration` is
`not_applicable -> pending -> registered -> released` (forward-only; a
`registered` or `released` charge requires `lien_registry_ref`, the
external registration record). The certificate query counts a property
link only while `lien_registration = 'registered'`: a pending, released or
never-registered charge contributes zero, the same posture as a stale
reading. The charge is registered through
`POST /v1/credit-lines/{id}/charge`; it is the property analogue of the
per-loan `POST /v1/loans/{id}/collateral/{collateral_id}/lien` route.

**Band changes and the notice.** A band change on a credit line is
history, never a mutable current state: `credit_line_adjustments` records
one row per transition with the band (`warning`, `restriction`,
`margin_call`, `freeze`, `lifted`), the reason in the customer's words and
the cure period the band carries. An operator records a transition through
`POST /v1/credit-lines/{id}/adjustments`, which emits the event and, once,
announces the change to the customer.

The announcement is a Sentin8:Post message addressed to the customer's
auth user - the same inbox the app already reads, never a second inbox.
The recipient is resolved through the ledger's public customer read: the
line carries the customer id by value, the read answers the auth user and
the email. The lending workload presents its certificate to Post
(`sentin8:post:write`), and the body carries the env. The notice is bounded
and never fatal: the transition is recorded and committed before it runs,
so a Post outage or a missing recipient leaves the record standing and
skips the notice. A repeat of the same (line, band, reason) is the
recorded transition and sends no second notice.

The wording is plain: what the band means for the customer, why the change
happened and how long they have to cure it. No internal band tokens, no
account numbers. The same contract as the decision and capture notices in
Bank8:Payments, so a customer reads one voice.

**The sweep chooses by yield.** Money moves by one rule in two
directions: idle money sits where it earns the most, and a repayment is
taken from where it earns the least, so the best-yielding money stays
invested. The two are one mechanism, not two features.

The rate is the LEDGER's, never lending's. A deposit product already
carries its rate as data in the ledger - a flat `interest_rate`, or a
`rate_tiers` ladder by balance - and the ledger accrues on it daily.
Lending does not copy that rate and does not infer it; it asks the
ledger, through the public API, for the effective annual rate of an
account at a moment, and the ledger answers with the rate its own
accrual would use. One rate source means the rate a repayment is chosen
by and the rate the customer is actually paid are the same number.

A rate answer carries WHEN it was observed. A rate is a reading, and a
reading has an age: a product whose rate has not been confirmed within
the policy's stale window contributes nothing to the choice, exactly
as a stale collateral price contributes nothing to the limit. A place
whose rate is unknown is not treated as the cheapest or the dearest; it
is not considered. This is the rule that keeps a sweep from taking
money out of a pot on yesterday's rate.

Locked money is not a repayment source. A term deposit earns more and
cannot be withdrawn to settle a purchase without a penalty, so it is
excluded from repayment whatever its rate. Whether idle money may be
parked in one is a separate, later question.

The second direction is the same rule: a repayment is taken from the place
that earns the least, so the best-yielding money stays invested. The
customer's places are ranked by the ledger's effective rate, lowest first;
a line's repayment account is one of the places, the settlement account is
never one, and the customer's cap still bounds the take.

What the sweep does, in order:

1. Claim the day's run for the line, before any money moves: the row is
   inserted at zero in the `running` status, and a second fire the same day
   finds that run and does nothing. Every way the run ends closes the row.
2. Read the customer's consent: which of the line's sweep sources are
   enabled, and the lowest cap across them. A line with NO enabled source
   takes nothing, because the sweep moves money out of a customer's account
   only from a source that customer opted into. The read runs under the
   tenant context like every other read: the row-level security on these
   tables knows the environment and returns nothing without it, and a query
   that silently sees no rows would read a customer's consent as a refusal
   to repay.
3. Ask the ledger for the customer's repayment places, ranked lowest yield
   first (`GET /v1/accounts/{id}/funding-places?order=least_yield_first&
   include_target=true&max_rate_age_hours=...&shortfall=...`). The ledger owns
   the rate rules: a place with an unknown or stale rate, a locked deposit
   and an empty account are left out there, and the order is applied there
   too; lending never re-orders and never infers a rate. `include_target` is
   true because the line's repayment account is one of the customer's places;
   the line's settlement account is never one (a draw leaves it and a
   repayment enters it, so taking from it moves nothing).
4. Take the lowest of the ceilings: the day's outstanding draws, what the
   places hold in total, and the customer's cap.
5. Plan the legs: the lowest-yielding place pays first, each giving at most
   what it holds, until the take is covered.
6. Post the legs as ONE ledger batch (`POST /v1/postings`): one `WITHDRAWAL`
   per place into the line's funding account. The ledger applies the batch
   atomically, so either every leg lands or none does.
7. Record one repayment row per source place and its allocations, and close
   the run, in one transaction. Each leg's allocation walks the outstanding
   draws in order, so the sum of a repayment's allocations equals its amount.

A line opens with its sweep settings copied from the deployment's catalog:
each source starts enabled or disabled exactly as the catalog declares it,
because a bank that offers a source and starts it participating is stating
its default and the customer's toggle is the opt-out.

The run's own record says what happened, never a placeholder. The day is
claimed at zero with a status that says it is still running, and the row is
closed with `completed`, `skipped` or `failed` and the amount that actually
moved before the function returns. A run that takes nothing closes as
`completed` at zero with the reason it took nothing; a run whose ledger
read failed closes as `failed`. The customer's repayment status reads that
row, so a failed run must never be left looking like a night that took
nothing: `nothing taken` is a claim the customer is entitled to trust.

The catalog is the deployment's vocabulary, not the engine's: a bank decides
which sources it offers (`credit_sweep_catalog`, written through
`PUT /v1/credit-sweeps/catalog` from the policy pack). The built-in pair is
the fallback only when an environment declares none. Replacing the catalog
governs what a NEW line copies and never rewrites a live customer's opt-in.

**A line has two accounts, and the customer chooses neither.** A sweep source is money that ARRIVES -
a dividend, a payroll deposit - and it arrives in an account. A source contributes only what has actually arrived
there, so a source the customer enabled but which has received nothing contributes nothing.

The line's own account is the bank's line-of-credit account for the line's denomination: an internal ledger
account the bank owns, one per environment, which a customer never sees. A card purchase leaves it on the way
to the merchant and a repayment enters it, so it carries what customers have drawn and not yet repaid. What one
customer owes is recorded on the line, never read off this shared account.

The line's repayment account is the customer's own account, bound once when the line opens and never changed by a
route. The line's own account is never the repayment account: money is drawn from it and repaid into it, and
taking repayment from the same account it settles through would move nothing.

A reading with no fresh rate, or a line with no repayment account, makes the run smaller, never wrong: nothing is
taken. If nothing is taken the run completes at zero and says so, because nothing taken is a result and not a
failure.

```mermaid
sequenceDiagram
    participant S as Authorization switch (payments)
    participant L as Bank8:Lending
    participant D as Bank8:Ledger
    S->>L: POST /v1/authorisations/{id}/capture (settled amount, reference)
    L->>L: the decision is approved, the draw is not yet made
    L->>D: POST /v1/postings (line account -> customer account)
    D-->>L: posting id
    L->>L: record the draw, adjust drawn
    L-->>S: the draw, with its posting
```

Rules the capture enforces (each is a test):

1. **Only an approved decision can be drawn.** A declined decision, or
   one whose amount is zero, has nothing to draw.
2. **The draw is idempotent per decision.** A decision is drawn at most
   once; a re-sent capture returns the recorded draw. The ledger's own
   idempotency key is `(line, decision)`, so a retry finds the posting
   rather than posting twice.
3. **The settled amount is inside the decision.** A capture for more than
   the decision approved is refused.
4. **The draw posts from the line's account.** The money moves from the
   ledger account bound to the line to the acquirer's settlement
   account, which is owed the purchase, through the ledger's public API.
   Lending holds no cross-schema grant and moves no money any other
   way.
5. **Every draw names its decision and its certificate.** The draw is
   the decision made concrete, and a dispute reads the limit that was
   enforced.

**Held and drawn are live, never carried forward.** The daily certificate
used to copy yesterday's `drawn` and `held` into today's, so a hold that
expired or a draw that settled could not change the available figure
until someone corrected it. The recompute now reads both from the
ledger: `held` is the sum of the active holds on the account the hold
reserves against - the line's REPAYMENT account, the customer's own
account, which is the account the authorization switch names when it
places the hold - and `drawn` is the line's posted draws. `held` is not
read from the line's settlement account: that account is the bank's and
is shared by every line, so its hold figure says nothing about one
customer. A stale reading is not carried: when the ledger cannot be
asked, the recompute refuses rather than guessing.

**The bank's day is the ledger's.** The certificate is issued for the
bank's business date, never the service's wall clock: the recompute, the
nightly certificate sweep and the nightly payback sweep all read
`GET /v1/business-date` from the ledger, so advancing the bank's day
moves every certificate and every sweep run with it. The certificate is
immutable per `(line, bank day)`: a recompute on the same bank day
returns the existing letter, and the day's letter is what a decision
enforces. Reading freshness stays the reading's real age against the
policy's stale window - advancing the bank's day re-prices the limit with
the readings the bank holds, it does not make them stale.

**The arranged facility is the line's headroom the ledger lets a hold
reserve.** A collateral-backed card holds against the customer's
repayment account, which holds no cash for the purchase. After a
certificate is issued and after any draw or repayment moves `drawn`, the
engine publishes `limit - drawn` as the arranged facility on the
repayment account (`PUT /v1/accounts/{id}/facility`). The ledger's hold
availability is `balance + facility - SUM(active holds)`, so the switch's
hold is backed by the line's own headroom: an approval reserves against
the line, and a second authorization sees the first's hold. The facility
is credit, never cash - the repayment sweep still reads the balance less
holds only, so it can never draw against a credit line. A facility that
cannot be published is logged and the certificate still stands: the
ledger then refuses a hold beyond the last published figure, never
approves beyond it.

**The certificate is issued on a schedule, after the payback sweep.**
A certificate used to be issued only when a recompute was asked for,
so a line's limit stayed at the day it was last requested and a JIT
decision had nothing to enforce. A declared daily schedule now issues
each active line's certificate once a day. The run is idempotent per
(line, day): the certificate table's `UNIQUE (line_id, as_of)` absorbs a
re-fire, and a certificate already issued that day is never replaced,
so the day's limit is immutable after issue exactly as a recompute
leaves it. One line's failure never fails the run - the run reports
each line, and a line whose ledger read fails is reported failed rather
than given a certificate built on a guess.

The schedule fires after the nightly payback sweep, never before it:
a repayment the sweep recorded restores availability, and a certificate
issued first would carry the pre-repayment drawn figure for the rest of
the day. A certificate reports when the next one is due (`next_as_of`,
the day after its `as_of`), derived and not stored, so the first screen
can say when the limit will next be recalculated.

Both fires arrive with Sentin8:Cron's workload certificate and no bearer
token (the TLS handshake IS the identity), so the internal schedule route
authenticates through the bearer-first certificate fallback (`auth::verify`)
and the `sentin8:cron` workload is granted the `bank8:lending:schedules:write`
scope the route checks.

**Money precision:** all amounts are `NUMERIC(28,10)`. Rounding is
applied per period at generation time and the residual is absorbed by
the final period, so the schedule closes exactly.
**Revolving products (interest-only):** the schedule's periods carry
interest dues only, with the principal due as a balloon at the final
period. Availability is `commitment - principal_disbursed`, and a
principal repayment reduces the drawn figure (restoring availability)
on an interest-only product - the `availabilityrestored` event carries
the restored figure. Term products do not restore: their schedule
amortizes once and the availability stays consumed.
## 4. API Surface

| Audience | Routes | Auth gate | Events emitted |
|---|---|---|---|
| Products | `GET/POST /v1/loan-products`, `GET /v1/loan-products/{id}`, `POST …/{id}/versions` | `bank8:lending:products:read` / `:write` | `product:upserted` |
| Templates | `GET/POST /v1/schedule-templates`, `GET /v1/schedule-templates/{id}`, `POST …/{id}/versions`, `POST …/{id}/simulate` | `bank8:lending:schedules:read` / `:write` | `schedule:generated` |
| Origination | `GET/POST /v1/applications`, `GET /v1/applications/{id}`, `POST …/{id}/approve`, `POST …/{id}/reject` | `bank8:lending:applications:read` / `:write` | `application:{submitted,approved,rejected}` |
| Loans | `GET/POST /v1/loans`, `GET /v1/loans/{id}`, `GET …/{id}/schedule`, `GET …/{id}/transactions`, `GET …/{id}/arrears` | `bank8:lending:loans:read` / `:write` | `loan:opened` |
| Schedule | `POST /v1/loans/schedule/preview`, `POST /v1/loans/{id}/schedule/regenerate` | `bank8:lending:schedules:write` | `schedule:regenerated` |
| Money | `POST /v1/loans/{id}/disburse`, `POST /v1/loans/{id}/repay`, `POST /v1/loans/{id}/refund-overpayment` | `bank8:lending:loans:write` | `loan:{disbursed,repayment:applied}` |
| Lifecycle | `POST /v1/loans/{id}/restructure`, `POST /v1/loans/{id}/write-off`, `POST /v1/loans/{id}/charge-off`, `POST /v1/loans/{id}/reduce-commitment` | `bank8:lending:loans:write` | `loan:{restructured,written_off,commitmentreduced}` |
| Collections | `GET /v1/collections/queue`, `POST /v1/loans/{id}/delinquency/pause`, `POST …/resume` | `bank8:lending:collections:read` / `:write` | `loan:delinquent` |
| Security | `GET/POST /v1/loans/{id}/collateral`, `POST /v1/loans/{id}/collateral/{cid}/refresh`, `POST /v1/loans/{id}/collateral/{cid}/lien`, `GET/POST /v1/loans/{id}/guarantors` | `bank8:lending:collateral:read` / `:write` | `collateral:{registered,refreshed,lienupdated}` |
| Internal | `POST /v1/internal/steps/execute` (Flow proxy-back), `POST /v1/internal/schedules/run` (Cron proxy-back: accrual, due, delinquency, `nightly_payback_sweep`, `nightly_certificate`) | Shield + M2M | `loan:accrued`, `loan:delinquent`, `credit:sweep:*`, `credit:certificate:issued` |
| Borrowing base: lines | `GET/POST /v1/credit-lines`, `GET /v1/credit-lines/{id}` | `bank8:lending:credit:lines:read` / `:write` | `credit:line:opened` |
| Borrowing base: certificate | `GET /v1/credit-lines/{id}/certificate`, `POST …/{id}/recompute`; a declared daily schedule issues every active line's certificate after the payback sweep | `bank8:lending:credit:certificates:read` / `:write` | `credit:certificate:issued` |
| Borrowing base: decisions | `POST /v1/authorisations`, `POST /v1/authorisations/{id}/capture` | `bank8:lending:credit:decisions:write` | `credit:authorisation:{approved,declined}`, `credit:draw:posted` |
| Borrowing base: sweeps | `GET /v1/credit-lines/{id}/sweeps`, `PUT …/{id}/sweeps/{source}`, `GET …/{id}/repayment-status` (latest customer-safe outcome) | `bank8:lending:credit:sweeps:read` / `:write` | `credit:sweep:{completed,skipped}` |
| Borrowing base: draws | `GET /v1/draws` | `bank8:lending:credit:draws:read` | `credit:draw:posted` |
| Borrowing base: feeds | `POST /v1/credit-lines/{id}/readings`, `PUT /v1/ltv-policies/{name}` | `bank8:lending:credit:collateral:write` / `bank8:lending:credit:policies:write` | `credit:reading:landed` |
| Borrowing base: bands | `POST /v1/credit-lines/{id}/adjustments` (record a band transition and tell the customer) | `bank8:lending:credit:adjustments:write` | `credit:line:bandchanged` |
| Admin/SDUI | `GET /v1/admin/ui/{page}`, `GET /v1/admin/overview` | `bank8:lending:admin` | - |

**Schedule preview contract** (writes nothing; journaled like
`/v1/contracts/simulate`):

```
POST /v1/loans/schedule/preview
{ "product_version_id": "...", "principal": "25000.00",
  "denomination": "CAD", "start_date": "2026-12-01",
  "template_version_id": "..." }

200 { "template_version_id": "...", "periods": [
        { "period_no": 1, "due_date": "2027-01-01",
          "principal_due": "…", "interest_due": "…", "fee_due": "…" } ],
      "totals": { "principal": "25000.00", "interest": "…" },
      "closes_to_zero": true }
422 when the generated schedule does not amortize to zero
```

**Allocation precedence** is declared by the product version
(`allocation_order`, default `penalty, fee, interest, principal`) and is
applied per repayment; the split is persisted in `payment_allocations`
so a repayment is always explainable after the fact.

**Admin/SDUI pages:** `overview`, `products`, `templates`,
`applications`, `loans`, `collections`, `collateral`, `config`, plus the policy
pages shared by every service (`policy-sets`, `policy-decisions`, and the
`bank8::sdui` `relations` / `attributes` views).

## 5. Cross-Cutting Concerns

- **Auth**: platform token pipeline; Shield is the only gate. A bearer
  JWT always wins; when no Authorization header is present the caller is
  the platform-workload certificate resolved from the TLS-injected
  `X-Sentin8-Client-Cert-*` headers (`auth::verify`), because the
  authorization switch presents a workload certificate and no token on
  the decision, hold and capture routes. A caller that is NOT a holder is
  not bound to one customer: `caller_customer` answers `None` for an M2M
  service token, for any operator token (`!is_holder()`, e.g. the
  env-admin console session) and for an env admin (`is_env_admin()`), and
  `owned_line` then admits any line in the tenant. Only a customer user
  token is narrowed to its own lines.
- **Tenant + RLS**: `set_tenant_context` on the same connection as the
  query; explicit `WHERE env_id = $N`; every table `ENABLE` + `FORCE ROW
  LEVEL SECURITY`. Loan-level rows additionally carry holder scoping so a
  customer sees only their own loans.
- **Identity**: the cycle worker's certificate-presenting Bus client is
  the single outbound identity (CERTFREE-4V); a failed mint fails the
  consume closed.
- **Ledger interaction**: posting via `POST /v1/postings`; reads via the
  public account, balance, and product APIs. A cross-schema grant on
  `ledger.*` is a defect.
- **Idempotency**: every movement carries a deterministic key
  (`loan:{id}:{kind}:{reference}`); the ledger's partial unique index on
  `(env_id, idempotency_key)` absorbs a retry. Accrual is unique per
  `(loan, date)`; due marking per `(loan, period, date)`; delinquency
  events per `(loan, transition)`.
- **Event emission**: MemBus refresh (fail-soft) → outbox row in the
  domain transaction → relay → Bus.
- **Audit**: `lending.audit_journal` in the same transaction plus Sys
  audit push. Approval, restructure, write-off, and delinquency pause all
  require an audited actor.
- **TLS**: PQ-TLS via `sentin8-tls`.

## 6. Failure Modes & Recovery

```mermaid
flowchart TD
    A[disburse request] --> B{guard passes?}
    B -->|no| C[422 with reason - no partial state]
    B -->|yes| D[post to ledger]
    D -->|ledger rejects| E[rollback loan state, surface ledger error verbatim]
    D -->|ledger accepts| F[record loan_transaction + posting id]
    F --> G{local commit fails?}
    G -->|yes| H[compensating reversal posting + alert]
    G -->|no| I[emit loan:disbursed]
```

| Failure | Behaviour |
|---|---|
| Ledger rejects a posting (module guard, balance, idempotency conflict) | Loan state not advanced; the ledger's reason is surfaced verbatim rather than rewritten. |
| Ledger unreachable | The movement fails closed with a retryable error; no local-only money state is ever recorded. |
| Local commit fails after the ledger accepted | A compensating reversal posting is issued and an alert raised - the pair is reconciled, never left ambiguous. |
| Cron retries an accrual run | Absorbed by the `(loan, date)` unique key. |
| Duplicate repayment submission | Absorbed by the ledger's idempotency key; the original result is returned. |
| Schedule generation cannot close to zero | Rejected at preview and at generation (`422`); no plug, no silent residual. |
| Cycle worker crash | Replays from the Valkey stream; all handlers are idempotent. |
| Cron retries a sweep run | Absorbed by the `(line, run_date)` unique key; a re-fire returns the recorded run and moves no money twice. |
| A sweep's ledger posting fails | No repayment is recorded; the run is marked `failed` with the ledger's reason verbatim, and the next run retries, because nothing was half-applied. |
| A source has no headroom | The run is `completed` at zero: the sweep walked its sources and found nothing to take, which is a result, not a failure. |

## 7. Concurrency & Performance Model

Pool capped (3-5). The hot path is the daily cycle: accrual and due
marking over the active loan set, batched per environment with a
bounded page size, single-writer per environment. Repayment is
per-loan row-locked (`SELECT … FOR UPDATE` on the loan) so two concurrent
repayments cannot both allocate against the same unpaid period; the
ledger's balance-row serialization handles the money side.

Schedule generation is pure computation and can run concurrently.

## 8. Invariants

1. **Loan before money.** A loan must be opened and not disbursed before
   a disbursement; a disbursement cannot exceed the remaining
   commitment.
2. **Every movement is a posting.** No loan balance is ever mutated
   locally; `loan_transactions.ledger_posting_id` is mandatory for money
   rows.
3. **Schedules close to zero.** `SUM(principal_due) == principal_disbursed`
   within currency scale, with the residual absorbed by the final
   period.
4. **Allocation is explainable.** Every repayment's split is persisted;
   the sum of allocations equals the repayment amount.
5. **Accrual is per-day unique.** One accrual per `(loan, date)`.
6. **Delinquency transitions are idempotent** - one event per
   transition.
7. **History is additive.** Restructure creates a new schedule revision
   and supersedes the previous; nothing is deleted. Write-off is a
   terminal status with postings.
8. **Product version is pinned.** A loan's product version does not
   change implicitly; migration is explicit and audited.
9. **No cross-service table access.** Lending never reads or writes
   `ledger.*`, `accounting.*`, `risk.*`, or `compliance.*` tables.
10. **A decision is drawn at most once.** The draw is idempotent per
    decision and the ledger's own idempotency backs the posting, so a
    retried capture converges on the recorded draw.
11. **Held and drawn are the ledger's, not yesterday's.** The
    certificate's `held` and `drawn` come from the live ledger on every
    recompute; an unreachable ledger refuses the recompute.
12. **A hold reserves against the line's repayment account, a draw posts
    from its settlement account.** The two accounts are never the same.
    The authorization switch places its hold on the customer's account -
    the line's repayment account - so the certificate's `held` is that
    account's live held figure: what is pending on one customer's card
    reduces that customer's limit and no one else's. The hold is backed
    by the arranged facility the engine publishes on that account (the
    line's headroom, `limit - drawn`), never by cash the customer did not
    deposit. A draw posts from the bank's settlement account to the
    acquirer's. The settlement account is shared by every line and its
    hold figure says nothing about one customer, so `held` is never read
    from it.
13. **A repayment is a posting, never a number edited by hand.** The
    sweep repays a line by posting money through the ledger's public API
    (a `WITHDRAWAL` from the source into the line's funding account) and
    recording the repayment against the draws it settles. Availability
    is restored by the posting being recorded, never by writing a
    smaller drawn figure: a repayment the ledger refused restores
    nothing.
14. **The sweep takes only what the customer enabled.** A line whose sweep
    sources are ALL disabled takes nothing, however much has arrived and
    however much is owed: the customer has authorised no debit. A source
    that is disabled, or capped, contributes nothing beyond its cap. The
    order of sources is engine policy and is never the customer's to set.
    A line's sources start participating exactly as the deployment's sweep
    catalog declares (`enabled_by_default`), so a bank that offers a source
    already participating is stating its default and the customer's toggle
    is the opt-out; the built-in catalog declares every source disabled and
    the shipped pack ships them disabled, so nothing participates until the
    customer says so.
15. **A sweep is idempotent per line per day, and says what happened.**
    One run a line a day, claimed at zero in the `running` status before any
    money moves, so a re-fired cron reuses the run and cannot repay twice.
    Every way the run can end closes the claimed row with `completed`,
    `skipped` or `failed` and the amount that actually moved: a run that
    failed is shown to the customer as needing review, never as a night
    that took nothing.
16. **A customer reaches only their own line.** Every route a customer
    calls binds the line to the caller's own identity, taken from the
    token's subject and never from the request. A customer who names
    another customer's line receives not-found, the same answer an
    unknown line receives, so the route does not reveal that the line
    exists. A LIST route binds every row it returns the same way: the
    customer's lines, the customer's draws, the customer's sweep
    settings - each query carries the caller's own customer id, so a
    customer's list holds exactly their own rows and no one else's. A
    list that returned every row in the environment would disclose
    another customer's limit, balance and purchases even though each
    single-row route is guarded. A service token is not bound: the
    authorization switch, the collateral feeds and the nightly sweep
    name any line, because a service acts for the bank and not for one
    customer. The row-level security on these tables scopes rows to an
    environment and does not know a customer, so it cannot supply this
    rule; the query must.
17. **A line settles through the bank's line-of-credit account.** The
    account a line draws from and repays into is an internal ledger
  account with product type `line_of_credit_account` and the line's
  denomination. Lending resolves the active account through the
  ledger's public API and binds it when the line opens; the request
  never accepts this backend account id. It is never a customer's
  account. The ledger's account list and account read answer a customer
  with customer accounts only, and the line response returns neither
  backend account id.
18. **A line repays from the customer's own account, bound once.** The
  repayment account is required when the line opens, is an active
  customer account in the line's denomination, and is verified by
  the ledger as belonging to the line's customer. M2M origination
  names the ledger customer row; a customer session is matched to
  that row through the auth-user link. No route changes the account
  and no route accepts it later from a customer.
19. **Customers see the sweep outcome, never its internal detail.** The
  latest status route answers whether a repayment was recorded,
  nothing was taken, or the outcome needs review, plus its date and
  amount. It never returns the sweep's internal detail, ledger error,
  posting id, or either backend account id. A failed local record
  after the ledger accepted a posting is shown as needing review, not
  as a claim that no money moved.
20. **The day's certificate is issued for every active line, once.** A
    declared daily schedule issues each active line's certificate after
    the nightly payback sweep, and a re-fire of that schedule issues
    nothing: the certificate already issued for that (line, day) stands
    unchanged. A line whose ledger read fails is reported failed and
    gets no certificate rather than one computed from a guess, and one
    line's failure never stops the others. The certificate reports the
    date the next one is due, so a screen can say when the limit will
    next be recalculated.
21. **The bank's day is the ledger's, and the facility follows the line's
    headroom.** The certificate's `as_of`, the nightly certificate day and
    the sweep's claim day all come from the ledger's business date, never
    the service's wall clock. After a certificate is issued and after any
    draw or repayment, the engine publishes `limit - drawn` as the
    arranged facility on the repayment account, so a hold the switch
    places is backed by the line's own headroom rather than the customer's
    cash. The facility is credit, never cash: it is never a repayment
    source and never a drawn substitute.

- **Contracts crate** - shared loan/schedule/allocation shapes for the
  SDK facade.
- **Policy suite** (`tests/policy.rs`) - seeded scope-mirror text with
  the handler-action parity matrix.
- **DB invariants** (`tests/db_invariants.rs`, live bank8 DB):
  FORCE-RLS rejection; `(loan, date)` accrual uniqueness absorbs a
  duplicate cycle; `payment_allocations` sum equals the repayment;
  schedule principal sums to the disbursed principal; a write-off is
  terminal and produces a posting id; restructure leaves the prior
  revision readable; no `lending` view references `ledger.*`.
- **Amortization golden tests** - hand-calculated schedules for
  equal-installment and equal-principal over 30/360 and actual/365,
  asserted to the cent, including the final-period residual.
- **Allocation tests** - partial payments, overpayment, penalty-first
  and principal-first orders.
- **OpenAPI drift** (`tests/openapi_drift.rs`).
- **Capture and draw rules** - pure functions over the decision and the
  settled amount, so the rules are proven with no ledger behind them:
  only an approved decision with an amount can be drawn, the settled
  amount must sit inside the decision, a decision is drawn at most
  once, and the availability arithmetic reads `held` and `drawn` from
  the figures it is handed rather than carrying the previous day's.
- **E2E** - UI-only through the BFF: apply → approve → disburse → repay
  → view schedule, driven from eTeller and eBank.

## 10. Open Questions

- Whether the schedule generator executes as a ledger-side Func module
  (fully sandboxed) or in-process with a Func hook at the boundaries.
  Current position: in-process generator with a `scheduled_event` hook,
  because the schedule is a pure function of contract data.
- Tranche disbursement on revolving products.
- Whether arrears include accrued-but-unapplied interest before the
  cycle boundary.

---

**Architecture & Design:** bank8:lending and its underlying concepts were designed by [Hamid Jahanzad](https://www.linkedin.com/in/hamidjahanzad/).
