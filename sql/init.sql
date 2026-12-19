-- SPDX-FileCopyrightText: Copyright Logically Magic Inc. <hello@logicallymagic.com>
-- SPDX-FileCopyrightText: Copyright Hamid Jahanzad <Hamid@Jahanzad.com>
-- SPDX-FileCopyrightText: Copyright Contributors to the Bank8:Lending
-- SPDX-License-Identifier: Apache-2.0

-- Bank8:Lending - the service's own schema `lending`
-- (schema-per-service): domain tables + lending.outbox /
-- lending.audit_journal producer tables, all FORCE-RLS env-scoped, per
-- services/lending/DESIGN.md §3.
-- No FKs or joins into ledger.* - a loan is a ledger account, and every
-- money movement posts through the ledger's PUBLIC posting API
-- (DESIGN.md §8 invariant).

CREATE SCHEMA IF NOT EXISTS lending;

-- ── Products and templates ───────────────────────────────────────────────

-- A lending product. Versioned: a loan pins the version it opened with, so
-- a product change never retroactively alters a live contract.
CREATE TABLE IF NOT EXISTS lending.loan_products (
    id              UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    env_id          UUID NOT NULL,
    name            TEXT NOT NULL,
    ledger_product_id UUID,                   -- the ledger product accounts bind to
    description     TEXT,
    status          TEXT NOT NULL DEFAULT 'active'
        CHECK (status IN ('draft', 'active', 'deprecated')),
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (env_id, name)
);
CREATE INDEX IF NOT EXISTS idx_lending_products_env ON lending.loan_products (env_id);

-- Immutable product versions. Every monetary and behavioural knob lives
-- here so a loan's terms are reconstructible from its version id alone.
CREATE TABLE IF NOT EXISTS lending.loan_product_versions (
    id                       UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    env_id                   UUID NOT NULL,
    loan_product_id          UUID NOT NULL REFERENCES lending.loan_products(id),
    version                  INT NOT NULL,
    schedule_template_version_id UUID,
    -- `equal_installment` | `equal_principal` | `interest_only`
    -- (`interest_only` = revolving: interest dues each period, principal
    -- due as a balloon; a principal repayment restores availability).
    amortization_method      TEXT NOT NULL
        CHECK (amortization_method IN
               ('equal_installment', 'equal_principal', 'interest_only')),
    -- `declining_balance` | `flat`
    interest_method          TEXT NOT NULL DEFAULT 'declining_balance'
        CHECK (interest_method IN ('declining_balance', 'flat')),
    -- `30_360` | `actual_365`
    day_count                TEXT NOT NULL DEFAULT 'actual_365'
        CHECK (day_count IN ('30_360', 'actual_365')),
    annual_rate              NUMERIC(12,8) NOT NULL DEFAULT 0,
    min_term_months          INT NOT NULL DEFAULT 1,
    max_term_months          INT NOT NULL DEFAULT 360,
    min_principal            NUMERIC(28,10) NOT NULL DEFAULT 0,
    max_principal            NUMERIC(28,10),
    -- Precedence applied to every repayment, e.g.
    -- 'penalty,fee,interest,principal'.
    allocation_order         TEXT NOT NULL DEFAULT 'penalty,fee,interest,principal',
    allow_tranche_disbursement BOOLEAN NOT NULL DEFAULT false,
    grace_days               INT NOT NULL DEFAULT 0,
    created_at               TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (loan_product_id, version)
);
CREATE INDEX IF NOT EXISTS idx_lending_product_versions_env
    ON lending.loan_product_versions (env_id, loan_product_id, version DESC);

-- Versioned, simulatable amortization definitions. The template version is
-- the unit a preview runs against, so a product decision has evidence
-- before it reaches a customer (BUSINESS.md §3.1).
CREATE TABLE IF NOT EXISTS lending.schedule_templates (
    id              UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    env_id          UUID NOT NULL,
    name            TEXT NOT NULL,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (env_id, name)
);
CREATE INDEX IF NOT EXISTS idx_lending_templates_env ON lending.schedule_templates (env_id);

CREATE TABLE IF NOT EXISTS lending.schedule_template_versions (
    id                  UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    env_id              UUID NOT NULL,
    schedule_template_id UUID NOT NULL REFERENCES lending.schedule_templates(id),
    version             INT NOT NULL,
    -- Free-form template parameters (rounding mode, period anchor, ...).
    parameters          JSONB NOT NULL DEFAULT '{}',
    created_at          TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (schedule_template_id, version)
);
CREATE INDEX IF NOT EXISTS idx_lending_template_versions_env
    ON lending.schedule_template_versions (env_id, schedule_template_id, version DESC);

-- ── Origination and loans ────────────────────────────────────────────────

CREATE TABLE IF NOT EXISTS lending.loan_applications (
    id                    UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    env_id                UUID NOT NULL,
    customer_id           UUID NOT NULL,
    loan_product_id       UUID NOT NULL REFERENCES lending.loan_products(id),
    requested_amount      NUMERIC(28,10) NOT NULL,
    requested_term_months INT NOT NULL,
    denomination          TEXT NOT NULL,
    status                TEXT NOT NULL DEFAULT 'draft'
        CHECK (status IN ('draft', 'submitted', 'approved', 'rejected')),
    decided_by            TEXT,
    decided_at            TIMESTAMPTZ,
    decision_reason       TEXT,
    created_at            TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at            TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS idx_lending_applications_env
    ON lending.loan_applications (env_id, status, created_at DESC);

-- The contract. `ledger_account_id` binds it to the ledger's asset account;
-- `commitment` is what was granted and `principal_disbursed` what has left.
CREATE TABLE IF NOT EXISTS lending.loans (
    id                    UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    env_id                UUID NOT NULL,
    application_id        UUID REFERENCES lending.loan_applications(id),
    customer_id           UUID NOT NULL,
    loan_product_version_id UUID NOT NULL REFERENCES lending.loan_product_versions(id),
    ledger_account_id     UUID,
    denomination          TEXT NOT NULL,
    commitment            NUMERIC(28,10) NOT NULL,
    principal_disbursed   NUMERIC(28,10) NOT NULL DEFAULT 0,
    annual_rate           NUMERIC(12,8) NOT NULL DEFAULT 0,
    term_months           INT NOT NULL,
    start_date            DATE NOT NULL,
    maturity_date         DATE,
    status                TEXT NOT NULL DEFAULT 'opened'
        CHECK (status IN ('opened', 'disbursed', 'restructured', 'written_off', 'closed')),
    schedule_revision     INT NOT NULL DEFAULT 1,
    created_at            TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at            TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS idx_lending_loans_env
    ON lending.loans (env_id, status, created_at DESC);
CREATE INDEX IF NOT EXISTS idx_lending_loans_customer
    ON lending.loans (env_id, customer_id);

-- Revisioned schedules. Restructure adds a new revision and supersedes the
-- previous one - history is additive, never deleted (BUSINESS.md §5 rule 7).
CREATE TABLE IF NOT EXISTS lending.loan_schedules (
    id              UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    env_id          UUID NOT NULL,
    loan_id         UUID NOT NULL REFERENCES lending.loans(id),
    revision        INT NOT NULL,
    status          TEXT NOT NULL DEFAULT 'active'
        CHECK (status IN ('active', 'superseded')),
    generated_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    principal_total NUMERIC(28,10) NOT NULL DEFAULT 0,
    interest_total  NUMERIC(28,10) NOT NULL DEFAULT 0,
    fee_total       NUMERIC(28,10) NOT NULL DEFAULT 0,
    UNIQUE (loan_id, revision)
);
CREATE INDEX IF NOT EXISTS idx_lending_schedules_loan
    ON lending.loan_schedules (env_id, loan_id, revision DESC);

CREATE TABLE IF NOT EXISTS lending.loan_schedule_periods (
    id              UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    env_id          UUID NOT NULL,
    schedule_id     UUID NOT NULL REFERENCES lending.loan_schedules(id) ON DELETE CASCADE,
    period_no       INT NOT NULL,
    due_date        DATE NOT NULL,
    principal_due   NUMERIC(28,10) NOT NULL DEFAULT 0,
    interest_due    NUMERIC(28,10) NOT NULL DEFAULT 0,
    fee_due         NUMERIC(28,10) NOT NULL DEFAULT 0,
    principal_paid  NUMERIC(28,10) NOT NULL DEFAULT 0,
    interest_paid   NUMERIC(28,10) NOT NULL DEFAULT 0,
    fee_paid        NUMERIC(28,10) NOT NULL DEFAULT 0,
    status          TEXT NOT NULL DEFAULT 'unpaid'
        CHECK (status IN ('unpaid', 'partial', 'paid', 'waived')),
    UNIQUE (schedule_id, period_no)
);
CREATE INDEX IF NOT EXISTS idx_lending_periods_schedule
    ON lending.loan_schedule_periods (env_id, schedule_id, period_no);
CREATE INDEX IF NOT EXISTS idx_lending_periods_due
    ON lending.loan_schedule_periods (env_id, due_date, status);

-- ── Money movements and accrual ──────────────────────────────────────────

-- Every movement with its ledger posting id. A money row without a posting
-- id is a defect, not a valid state.
CREATE TABLE IF NOT EXISTS lending.loan_transactions (
    id                UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    env_id            UUID NOT NULL,
    loan_id           UUID NOT NULL REFERENCES lending.loans(id),
    -- disbursement | repayment | fee | interest_application | refund |
    -- write_off | charge_off | accrual
    kind              TEXT NOT NULL,
    amount            NUMERIC(28,10) NOT NULL,
    denomination      TEXT NOT NULL,
    value_date        DATE NOT NULL,
    ledger_posting_id UUID,
    -- Deterministic: loan:{id}:{kind}:{reference}. The ledger's partial
    -- unique index on (env_id, idempotency_key) absorbs a retry.
    idempotency_key   TEXT NOT NULL,
    created_by        TEXT,
    created_at        TIMESTAMPTZ NOT NULL DEFAULT now(),
    -- A money movement without a posting id is only valid for accruals,
    -- which are bookkeeping positions rather than cash.
    CONSTRAINT loan_txn_posting_required CHECK (
        kind = 'accrual' OR ledger_posting_id IS NOT NULL
    ),
    UNIQUE (env_id, idempotency_key)
);
CREATE INDEX IF NOT EXISTS idx_lending_txns_loan
    ON lending.loan_transactions (env_id, loan_id, value_date DESC);

-- How each repayment split across the product's allocation order. Persisted
-- so a repayment is always explainable after the fact (BUSINESS.md §3).
CREATE TABLE IF NOT EXISTS lending.payment_allocations (
    id             UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    env_id         UUID NOT NULL,
    loan_transaction_id UUID NOT NULL REFERENCES lending.loan_transactions(id) ON DELETE CASCADE,
    period_no      INT NOT NULL,
    penalty_amount NUMERIC(28,10) NOT NULL DEFAULT 0,
    fee_amount     NUMERIC(28,10) NOT NULL DEFAULT 0,
    interest_amount NUMERIC(28,10) NOT NULL DEFAULT 0,
    principal_amount NUMERIC(28,10) NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS idx_lending_allocations_txn
    ON lending.payment_allocations (env_id, loan_transaction_id);

-- One accrual per (loan, date): a cron retry can never double-accrue.
CREATE TABLE IF NOT EXISTS lending.loan_accruals (
    id              UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    env_id          UUID NOT NULL,
    loan_id         UUID NOT NULL REFERENCES lending.loans(id),
    accrual_date    DATE NOT NULL,
    interest_amount NUMERIC(28,10) NOT NULL DEFAULT 0,
    applied         BOOLEAN NOT NULL DEFAULT false,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (loan_id, accrual_date)
);
CREATE INDEX IF NOT EXISTS idx_lending_accruals_loan
    ON lending.loan_accruals (env_id, loan_id, accrual_date DESC);

-- ── Delinquency, restructure, write-off, security ────────────────────────

CREATE TABLE IF NOT EXISTS lending.delinquency_state (
    id              UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    env_id          UUID NOT NULL,
    loan_id         UUID NOT NULL REFERENCES lending.loans(id),
    -- 'current' | 'delinquent' | 'paused'
    state           TEXT NOT NULL DEFAULT 'current'
        CHECK (state IN ('current', 'delinquent', 'paused')),
    days_overdue    INT NOT NULL DEFAULT 0,
    oldest_due_date DATE,
    arrears_amount  NUMERIC(28,10) NOT NULL DEFAULT 0,
    updated_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (env_id, loan_id)
);
CREATE INDEX IF NOT EXISTS idx_lending_delinquency_env
    ON lending.delinquency_state (env_id, state, days_overdue DESC);

CREATE TABLE IF NOT EXISTS lending.restructures (
    id                UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    env_id            UUID NOT NULL,
    loan_id           UUID NOT NULL REFERENCES lending.loans(id),
    kind              TEXT NOT NULL CHECK (kind IN ('reschedule', 're_age')),
    from_revision     INT NOT NULL,
    to_revision       INT NOT NULL,
    reason            TEXT NOT NULL,
    actor             TEXT NOT NULL,
    created_at        TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS idx_lending_restructures_loan
    ON lending.restructures (env_id, loan_id);

CREATE TABLE IF NOT EXISTS lending.write_offs (
    id                UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    env_id            UUID NOT NULL,
    loan_id           UUID NOT NULL REFERENCES lending.loans(id),
    -- write_off | charge_off
    kind              TEXT NOT NULL CHECK (kind IN ('write_off', 'charge_off')),
    principal_amount  NUMERIC(28,10) NOT NULL DEFAULT 0,
    interest_amount   NUMERIC(28,10) NOT NULL DEFAULT 0,
    ledger_posting_id UUID,
    reason            TEXT NOT NULL,
    actor             TEXT NOT NULL,
    created_at        TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS idx_lending_write_offs_loan
    ON lending.write_offs (env_id, loan_id);

CREATE TABLE IF NOT EXISTS lending.collateral (
    id              UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    env_id          UUID NOT NULL,
    loan_id         UUID NOT NULL REFERENCES lending.loans(id),
    collateral_type TEXT NOT NULL,
    description     TEXT,
    valuation       NUMERIC(28,10) NOT NULL DEFAULT 0,
    denomination    TEXT NOT NULL,
    valued_at       DATE NOT NULL,
    -- How the current valuation arrived: 'manual' (an officer typed it) or
    -- 'feed' (an automated valuation reading landed). A feed-sourced
    -- valuation may be refreshed; a manual one is replaced only by an
    -- audited re-valuation, never silently overwritten.
    refresh_source  TEXT NOT NULL DEFAULT 'manual'
                    CHECK (refresh_source IN ('manual', 'feed')),
    -- Lien registration state. A secured card facility may issue only
    -- against a REGISTERED lien - 'pending' and 'released' block issuance
    -- (a guard, not a suggestion). The registry reference names the
    -- external registration record.
    lien_registration TEXT NOT NULL DEFAULT 'not_applicable'
                      CHECK (lien_registration IN
                             ('not_applicable', 'pending', 'registered', 'released')),
    lien_registry_ref TEXT,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now()
);
-- Schema evolution: the CREATE body above only builds on a fresh database;
-- an already-provisioned one silently never gains columns from it.
ALTER TABLE lending.collateral ADD COLUMN IF NOT EXISTS refresh_source
    TEXT NOT NULL DEFAULT 'manual';
ALTER TABLE lending.collateral ADD COLUMN IF NOT EXISTS lien_registration
    TEXT NOT NULL DEFAULT 'not_applicable';
ALTER TABLE lending.collateral ADD COLUMN IF NOT EXISTS lien_registry_ref TEXT;
DO $$
BEGIN
    IF NOT EXISTS (SELECT 1 FROM pg_constraint
                    WHERE conname = 'collateral_refresh_source_check') THEN
        ALTER TABLE lending.collateral ADD CONSTRAINT collateral_refresh_source_check
            CHECK (refresh_source IN ('manual', 'feed'));
    END IF;
    IF NOT EXISTS (SELECT 1 FROM pg_constraint
                    WHERE conname = 'collateral_lien_registration_check') THEN
        ALTER TABLE lending.collateral ADD CONSTRAINT collateral_lien_registration_check
            CHECK (lien_registration IN
                   ('not_applicable', 'pending', 'registered', 'released'));
    END IF;
END $$;
CREATE INDEX IF NOT EXISTS idx_lending_collateral_loan
    ON lending.collateral (env_id, loan_id);

CREATE TABLE IF NOT EXISTS lending.guarantors (
    id              UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    env_id          UUID NOT NULL,
    loan_id         UUID NOT NULL REFERENCES lending.loans(id),
    customer_id     UUID NOT NULL,
    guaranteed_amount NUMERIC(28,10) NOT NULL DEFAULT 0,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS idx_lending_guarantors_loan
    ON lending.guarantors (env_id, loan_id);

CREATE TABLE IF NOT EXISTS lending.rate_changes (
    id              UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    env_id          UUID NOT NULL,
    loan_id         UUID NOT NULL REFERENCES lending.loans(id),
    new_annual_rate NUMERIC(12,8) NOT NULL,
    effective_date  DATE NOT NULL,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS idx_lending_rate_changes_loan
    ON lending.rate_changes (env_id, loan_id, effective_date DESC);

-- ── Syndication ─────────────────────────────────────────────────
--
-- Several lenders funding one loan. The bank's own lead share is an ordinary
-- participant row, never an implicit remainder: treating it as the remainder
-- works until a participant is added mid-loan, at which point the lead's take
-- changes without anyone deciding that.

CREATE TABLE IF NOT EXISTS lending.syndication_shares (
    id                      UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    env_id                  UUID NOT NULL,
    loan_id                 UUID NOT NULL REFERENCES lending.loans(id),
    -- The account that funds this participant's portion and receives its
    -- repayments. An external lender is an account like any other, and the
    -- bank's lead share is a row here too.
    participant_account_id  UUID NOT NULL,
    -- Proportion of one (0.4 = 40%). Fractions in force on any date must sum to
    -- exactly one while the loan is fully syndicated.
    share_fraction          NUMERIC(20,10) NOT NULL
        CHECK (share_fraction > 0 AND share_fraction <= 1),
    -- Effective-dated because a participant can sell down mid-loan. The window is
    -- [effective_from, effective_to) - the end is EXCLUSIVE, so a sell-down dated
    -- X and its replacement starting X do not both apply on X.
    effective_from          DATE NOT NULL,
    effective_to            DATE,
    created_at              TIMESTAMPTZ NOT NULL DEFAULT now(),
    CONSTRAINT syndication_share_window_valid
        CHECK (effective_to IS NULL OR effective_to > effective_from)
);
CREATE INDEX IF NOT EXISTS idx_lending_syndication_shares_loan
    ON lending.syndication_shares (env_id, loan_id, effective_from);

-- One allocation row per (movement, participant). This is the idempotency spine:
-- a replayed movement collides rather than paying the same participant twice, and
-- the rows are the record from which a payment can be re-explained after the
-- register has changed.
CREATE TABLE IF NOT EXISTS lending.syndication_allocations (
    id                      UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    env_id                  UUID NOT NULL,
    loan_id                 UUID NOT NULL REFERENCES lending.loans(id),
    -- The movement being split. A loan transaction id, not a new movement.
    loan_transaction_id     UUID NOT NULL,
    participant_account_id  UUID NOT NULL,
    -- The share in force on the MOVEMENT's date, frozen here: allocation is by
    -- that share, never by today's.
    share_fraction          NUMERIC(20,10) NOT NULL CHECK (share_fraction > 0),
    amount                  NUMERIC(28,10) NOT NULL CHECK (amount > 0),
    created_at              TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (loan_transaction_id, participant_account_id)
);
CREATE INDEX IF NOT EXISTS idx_lending_syndication_allocations_txn
    ON lending.syndication_allocations (env_id, loan_transaction_id);

-- ── Borrowing base ───────────────────────────────────────────────────────
--
-- The credit-decisioning engine for collateral-backed lines: the daily
-- certificate (immutable per day), the JIT decision with its certificate
-- provenance, the adjustment bands, the repayment sweep and the authored
-- LTV ladder. Moved from the maple8 private vertical - the engine is
-- arithmetic plus schema; the competitive IP is the authored policy DATA,
-- which ships as an operator's policy pack, never as bank8 defaults.
--
-- Layering (one answer per layer): the LEDGER derives the substrate
-- availability (the product's declared credit_limit less balance);
-- THIS subdomain computes the collateral-driven daily limit (always the
-- tighter of the two); the facility draw/repay is the lending contract.

-- One line per customer: the card's binding. The limit itself is NOT here -
-- it is recomputed daily into an immutable certificate.
CREATE TABLE IF NOT EXISTS lending.credit_lines (
    id              UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    env_id          UUID NOT NULL,
    customer_id     UUID NOT NULL,
    card_id         TEXT,
    -- The ledger account that funds the line. Holds on it are the line's
    -- held amount and a draw posts from it. A line with no account could
    -- neither reserve nor settle, so the binding is part of opening one.
    -- The account is the ledger's id, held by value: cross-service identity
    -- is by value, never a foreign key.
    account_id      UUID NOT NULL,
    -- The customer's active account, verified through the ledger and bound
    -- once when the line opens. It is not customer-selectable or changeable
    -- through this service. It must differ from the internal settlement
    -- account above.
    repayment_account_id UUID NOT NULL,
    status          TEXT NOT NULL DEFAULT 'active'
                    CHECK (status IN ('active', 'frozen', 'closed')),
    denomination    TEXT NOT NULL,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (env_id, customer_id)
);
CREATE INDEX IF NOT EXISTS idx_lending_credit_lines_env
    ON lending.credit_lines (env_id);

-- Schema evolution: the CREATE body above only builds on a fresh database;
-- an already-provisioned one silently never gains columns from it. The two
-- account bindings are declared idempotently, nullable here because a row
-- written before the bindings existed has no account to name: such a line is
-- unbound and the readers treat it as having no repayment account - it takes
-- nothing from a sweep rather than guessing a place to take from.
ALTER TABLE lending.credit_lines
    ADD COLUMN IF NOT EXISTS account_id UUID;
ALTER TABLE lending.credit_lines
    ADD COLUMN IF NOT EXISTS repayment_account_id UUID;

-- WHERE a line reads collateral (a position scope, a property reference):
-- this row names the source, never the value. Distinct from the per-loan
-- `collateral` registry - that is security pledged against a contract;
-- this is a feed pointer a certificate consumes.
CREATE TABLE IF NOT EXISTS lending.credit_collateral_links (
    id              UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    env_id          UUID NOT NULL,
    line_id         UUID NOT NULL REFERENCES lending.credit_lines(id),
    source_kind     TEXT NOT NULL
                    CHECK (source_kind IN ('securities', 'property', 'cash')),
    source_ref      TEXT NOT NULL,
    -- The registered charge (lien) behind a property link: the second
    -- charge that secures a line. A property reading backs a line
    -- only while its charge is `registered`; `pending`, `released` and
    -- `not_applicable` contribute zero (DESIGN.md "The registered charge").
    -- The registry reference names the external registration record.
    lien_registration TEXT NOT NULL DEFAULT 'not_applicable'
                      CHECK (lien_registration IN
                             ('not_applicable', 'pending', 'registered', 'released')),
    lien_registry_ref TEXT,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (line_id, source_kind, source_ref)
);
-- Schema evolution: an already-provisioned database gains the charge
-- columns idempotently beside the CREATE above.
ALTER TABLE lending.credit_collateral_links
    ADD COLUMN IF NOT EXISTS lien_registration TEXT NOT NULL DEFAULT 'not_applicable';
ALTER TABLE lending.credit_collateral_links
    ADD COLUMN IF NOT EXISTS lien_registry_ref TEXT;

-- Immutable feed readings: the recompute input, never overwritten. A new
-- reading is new truth; the certificate names what it consumed.
-- `encumbrance` is what is already secured against the asset at the time
-- of the reading - a property's first mortgage and any other registered
-- charge. A second charge sits behind the first, so the class lends its
-- LTV share of value LESS this figure. Zero for a securities position.
CREATE TABLE IF NOT EXISTS lending.credit_collateral_valuations (
    id              UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    env_id          UUID NOT NULL,
    link_id         UUID NOT NULL REFERENCES lending.credit_collateral_links(id),
    value           NUMERIC(28,10) NOT NULL CHECK (value >= 0),
    -- The LOW end of a confidence interval when a feed provides one;
    -- underwriting never rides the point estimate.
    confidence_low  NUMERIC(28,10),
    -- What is already secured against the asset (a property's first
    -- mortgage and any registered charge). Never negative; a negative
    -- figure is a feed defect and is refused with the value.
    encumbrance     NUMERIC(28,10) NOT NULL DEFAULT 0 CHECK (encumbrance >= 0),
    observed_at     TIMESTAMPTZ NOT NULL,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS idx_lending_credit_valuations_link
    ON lending.credit_collateral_valuations (link_id, observed_at);

-- Schema evolution: the CREATE body above only builds on a fresh database;
-- an already-provisioned one silently never gains columns from it. A reading
-- written before encumbrance existed secures the asset against nothing, which
-- is what a zero already means.
ALTER TABLE lending.credit_collateral_valuations
    ADD COLUMN IF NOT EXISTS encumbrance NUMERIC(28,10) NOT NULL DEFAULT 0;

-- The authored LTV ladder as versioned data: asset classes, LTVs,
-- concentration caps, the hard combined ceiling, the stale window. The
-- policy VALUES are the operator's product decision (the private IP) -
-- bank8 ships the scaffolding, never the values.
CREATE TABLE IF NOT EXISTS lending.credit_ltv_policies (
    id              UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    env_id          UUID NOT NULL,
    name            TEXT NOT NULL,
    status          TEXT NOT NULL DEFAULT 'draft'
                    CHECK (status IN ('draft', 'active', 'deprecated')),
    parameters      JSONB NOT NULL DEFAULT '[]',
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (env_id, name)
);

-- One per (line, day): the limit for the day, immutable after issue.
-- Intraday collateral swings never re-price a certificate.
CREATE TABLE IF NOT EXISTS lending.borrowing_base_certificates (
    id              UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    env_id          UUID NOT NULL,
    line_id         UUID NOT NULL REFERENCES lending.credit_lines(id),
    as_of           DATE NOT NULL,
    credit_limit    NUMERIC(28,10) NOT NULL CHECK (credit_limit >= 0),
    drawn           NUMERIC(28,10) NOT NULL DEFAULT 0,
    held            NUMERIC(28,10) NOT NULL DEFAULT 0,
    available       NUMERIC(28,10) NOT NULL CHECK (available >= 0),
    -- The plain-language breakdown rows (the transparency contract):
    -- [{key, label, amount}] ordered, ending at `available`.
    rows            JSONB NOT NULL DEFAULT '[]',
    policy_id       UUID REFERENCES lending.credit_ltv_policies(id),
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (line_id, as_of)
);
CREATE INDEX IF NOT EXISTS idx_lending_credit_certs_line
    ON lending.borrowing_base_certificates (line_id, as_of);

-- Every JIT decision: inputs, the certificate it read, the outcome, the
-- latency - the audit spine a dispute or an examination reads. A decision
-- that cannot be traced to the limit it enforced cannot be defended.
CREATE TABLE IF NOT EXISTS lending.credit_decisions (
    id                  UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    env_id              UUID NOT NULL,
    line_id             UUID NOT NULL REFERENCES lending.credit_lines(id),
    certificate_id      UUID NOT NULL
                        REFERENCES lending.borrowing_base_certificates(id),
    -- The caller's idempotency reference (the network authorisation id):
    -- a re-sent decision returns the original, never a second.
    external_ref        TEXT NOT NULL,
    amount              NUMERIC(28,10) NOT NULL CHECK (amount > 0),
    outcome             TEXT NOT NULL
                        CHECK (outcome IN ('approve', 'approve_partial', 'decline')),
    approved_amount     NUMERIC(28,10) NOT NULL DEFAULT 0,
    -- The funding tranche the waterfall picked.
    tranche             TEXT,
    decline_reason      TEXT,
    -- The ledger hold id once the reservation lands.
    hold_id             TEXT,
    -- The draw: an approved decision becomes one when the purchase
    -- settles. A decision is drawn at most once, which a guarded UPDATE on
    -- `drawn_at IS NULL` enforces, and the posting id is the ledger's answer.
    drawn_amount        NUMERIC(28,10) CHECK (drawn_amount > 0),
    draw_posting_id     UUID,
    drawn_at            TIMESTAMPTZ,
    latency_ms          INT NOT NULL DEFAULT 0,
    decided_at           TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (line_id, external_ref)
);
CREATE INDEX IF NOT EXISTS idx_lending_credit_decisions_line
    ON lending.credit_decisions (line_id, decided_at);

-- Schema evolution: the CREATE body above only builds on a fresh database;
-- an already-provisioned one silently never gains columns from it. A decision
-- recorded before the draw existed has not been drawn, which is what a NULL
-- draw is: the guarded UPDATE admits the first draw exactly once.
ALTER TABLE lending.credit_decisions
    ADD COLUMN IF NOT EXISTS drawn_amount NUMERIC(28,10);
ALTER TABLE lending.credit_decisions
    ADD COLUMN IF NOT EXISTS draw_posting_id UUID;
ALTER TABLE lending.credit_decisions
    ADD COLUMN IF NOT EXISTS drawn_at TIMESTAMPTZ;

-- Band transitions (warning / restriction / margin_call / freeze / lifted):
-- history is the record, never a mutable current-state.
CREATE TABLE IF NOT EXISTS lending.credit_line_adjustments (
    id              UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    env_id          UUID NOT NULL,
    line_id         UUID NOT NULL REFERENCES lending.credit_lines(id),
    band            TEXT NOT NULL
                    CHECK (band IN ('warning', 'restriction', 'margin_call', 'freeze', 'lifted')),
    reason          TEXT NOT NULL,
    notice_days     INT,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (line_id, band, reason)
);

-- The customer's sweep configuration: which sources may repay. The ORDER
-- is the engine's policy; the customer only toggles participation.
CREATE TABLE IF NOT EXISTS lending.credit_sweep_settings (
    id              UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    env_id          UUID NOT NULL,
    line_id         UUID NOT NULL REFERENCES lending.credit_lines(id),
    source          TEXT NOT NULL,
    label           TEXT NOT NULL,
    enabled         BOOLEAN NOT NULL DEFAULT false,
    cap             NUMERIC(28,10),
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (line_id, source)
);

-- One sweep execution, idempotent per (line, date). What it repaid is a
-- lending repayment through the normal facility path. A claimed run starts
-- `running` and is closed with `completed`, `skipped` or `failed` and the
-- amount that actually moved: a run that failed must never be left looking
-- like a night that took nothing.
CREATE TABLE IF NOT EXISTS lending.credit_sweep_runs (
    id              UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    env_id          UUID NOT NULL,
    line_id         UUID NOT NULL REFERENCES lending.credit_lines(id),
    run_date        DATE NOT NULL,
    amount          NUMERIC(28,10) NOT NULL DEFAULT 0,
    status          TEXT NOT NULL DEFAULT 'running'
                    CHECK (status IN ('running', 'completed', 'skipped', 'failed')),
    detail          TEXT,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (line_id, run_date)
);
-- Schema evolution: a database that predates the `running` claim still
-- carries the narrower three-state check, so a run that is claimed fails on
-- INSERT and the day can never be taken at all. Widen the vocabulary
-- idempotently to the lifecycle the runner writes.
DO $$
BEGIN
    IF EXISTS (
        SELECT 1 FROM pg_constraint
         WHERE conname = 'credit_sweep_runs_status_check'
           AND conrelid = 'lending.credit_sweep_runs'::regclass
    ) THEN
        ALTER TABLE lending.credit_sweep_runs
            DROP CONSTRAINT credit_sweep_runs_status_check;
    END IF;
    ALTER TABLE lending.credit_sweep_runs
        ADD CONSTRAINT credit_sweep_runs_status_check
        CHECK (status IN ('running', 'completed', 'skipped', 'failed'));
EXCEPTION WHEN duplicate_object THEN
    NULL;
END $$;

-- A repayment of a line: money that came back in and the draws it settled.
-- This is what restores availability. The certificate's drawn figure is the
-- posted draws LESS the repayments allocated against them, so a repayment
-- is counted only once its posting is recorded: a repayment the ledger
-- refused restored nothing and is not here.
-- One row per repayment, carrying the ledger posting as its evidence; the
-- allocations to individual draws are `credit_repayment_allocations`.
CREATE TABLE IF NOT EXISTS lending.credit_repayments (
    id              UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    env_id          UUID NOT NULL,
    line_id         UUID NOT NULL REFERENCES lending.credit_lines(id),
    -- The sweep run that made this repayment, when one did.
    sweep_run_id    UUID REFERENCES lending.credit_sweep_runs(id),
    amount          NUMERIC(28,10) NOT NULL CHECK (amount > 0),
    denomination     TEXT NOT NULL,
    -- The source account the money came from, per the sweep's policy.
    source_account  UUID NOT NULL,
    -- The line's own funding account, where the money lands.
    destination_account UUID NOT NULL,
    -- The ledger posting: the evidence that the money really moved.
    posting_id      UUID NOT NULL,
    repaid_at       TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS idx_lending_credit_repayments_line
    ON lending.credit_repayments (line_id, repaid_at);

-- How one repayment was spread across the draws it settles. The sum of a
-- repayment's allocations equals its amount (the explainable-allocation
-- invariant, the same one every lending repayment obeys).
CREATE TABLE IF NOT EXISTS lending.credit_repayment_allocations (
    id              UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    env_id          UUID NOT NULL,
    repayment_id    UUID NOT NULL REFERENCES lending.credit_repayments(id),
    decision_id     UUID NOT NULL REFERENCES lending.credit_decisions(id),
    amount          NUMERIC(28,10) NOT NULL CHECK (amount > 0),
    UNIQUE (repayment_id, decision_id)
);
CREATE INDEX IF NOT EXISTS idx_lending_credit_repay_alloc_decision
    ON lending.credit_repayment_allocations (decision_id);

-- The sweep-source CATALOG a deployment offers its customers. This is
-- product vocabulary (a bank decides which sources it lets a customer
-- sweep from), so it is env-scoped DATA, not a compiled constant: a
-- deployment's policy pack declares its sources here at enrolment, and the
-- open engine's built-in catalog is only the fallback when an environment
-- declares none. Order is display order; the waterfall itself is engine
-- policy and is not settable here.
CREATE TABLE IF NOT EXISTS lending.credit_sweep_catalog (
    id              UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    env_id          UUID NOT NULL,
    source          TEXT NOT NULL,
    label           TEXT NOT NULL,
    enabled_by_default BOOLEAN NOT NULL DEFAULT false,
    display_order   INT NOT NULL DEFAULT 0,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (env_id, source)
);

-- ── Env-scoped RLS (every table) ─────────────────────────────────────────
DO $$
DECLARE t TEXT;
BEGIN
    FOREACH t IN ARRAY ARRAY[
        'loan_products','loan_product_versions','schedule_templates',
        'schedule_template_versions','loan_applications','loans',
        'loan_schedules','loan_schedule_periods','loan_transactions',
        'payment_allocations','loan_accruals','delinquency_state',
        'restructures','write_offs','collateral','guarantors','rate_changes',
        'syndication_shares','syndication_allocations',
        'credit_lines','credit_collateral_links','credit_collateral_valuations',
        'credit_ltv_policies','borrowing_base_certificates','credit_decisions',
        'credit_line_adjustments','credit_sweep_settings','credit_sweep_runs',
        'credit_sweep_catalog','credit_repayments','credit_repayment_allocations'
    ] LOOP
        EXECUTE format('ALTER TABLE lending.%I ENABLE ROW LEVEL SECURITY', t);
        EXECUTE format('ALTER TABLE lending.%I FORCE ROW LEVEL SECURITY', t);
        EXECUTE format('DROP POLICY IF EXISTS %I_dml ON lending.%I', t, t);
        EXECUTE format(
            'CREATE POLICY %I_dml ON lending.%I USING (sentin8_context_initialized() AND env_id = sentin8_current_env_id()) WITH CHECK (sentin8_context_initialized() AND env_id = sentin8_current_env_id())',
            t, t
        );
    END LOOP;
END $$;

-- The grant is authoritative: REVOKE first, so re-applying over a database where
-- broader privileges had once been granted results in the state this file
-- describes rather than preserving the older, wider grant.
DO $$
BEGIN
    IF EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'bank8_lending_service') THEN
        REVOKE ALL ON lending.syndication_shares FROM bank8_lending_service;
        REVOKE ALL ON lending.syndication_allocations FROM bank8_lending_service;
        -- Shares are configuration and are superseded by a later row, never
        -- updated in place; allocations are immutable history.
        GRANT SELECT, INSERT, UPDATE ON lending.syndication_shares TO bank8_lending_service;
        GRANT SELECT, INSERT ON lending.syndication_allocations TO bank8_lending_service;
    END IF;
END $$;

-- ── Producer tables (DBX §6.7 outbox, §6.8 audit journal) ───────────────

CREATE TABLE IF NOT EXISTS lending.outbox (
    id              UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    env_id          UUID NOT NULL,
    event_type      TEXT NOT NULL,
    aggregate_type  TEXT,
    aggregate_id    TEXT,
    stream_family   TEXT NOT NULL,
    payload         JSONB NOT NULL,
    publisher_id_token  TEXT,
    publisher_subject   TEXT,
    relayed         BOOLEAN NOT NULL DEFAULT false,
    relayed_at      TIMESTAMPTZ,
    relay_attempts  INT NOT NULL DEFAULT 0,
    next_retry_at   TIMESTAMPTZ,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS idx_lending_outbox_unrelayed
    ON lending.outbox (created_at) WHERE relayed = false;
ALTER TABLE lending.outbox ENABLE ROW LEVEL SECURITY;
ALTER TABLE lending.outbox FORCE ROW LEVEL SECURITY;
DROP POLICY IF EXISTS outbox_select ON lending.outbox;
CREATE POLICY outbox_select ON lending.outbox FOR SELECT
    USING (sentin8_context_initialized() AND env_id = sentin8_current_env_id());
DROP POLICY IF EXISTS outbox_insert ON lending.outbox;
CREATE POLICY outbox_insert ON lending.outbox FOR INSERT
    WITH CHECK (sentin8_context_initialized() AND env_id = sentin8_current_env_id());
DROP POLICY IF EXISTS outbox_update ON lending.outbox;
CREATE POLICY outbox_update ON lending.outbox FOR UPDATE
    USING (sentin8_context_initialized() AND env_id = sentin8_current_env_id());
CREATE OR REPLACE FUNCTION lending.lending_notify_outbox() RETURNS TRIGGER
LANGUAGE plpgsql AS $fn$
BEGIN
    PERFORM pg_notify('lending_outbox_changed', '');
    RETURN NEW;
END;
$fn$;
DROP TRIGGER IF EXISTS lending_outbox_notify_trigger ON lending.outbox;
CREATE TRIGGER lending_outbox_notify_trigger
    AFTER INSERT ON lending.outbox
    FOR EACH ROW
    EXECUTE FUNCTION lending.lending_notify_outbox();

CREATE TABLE IF NOT EXISTS lending.audit_journal (
    id              UUID PRIMARY KEY,
    env_id          UUID NOT NULL,
    action          TEXT NOT NULL,
    target_resource_type TEXT,
    target_resource_id    TEXT,
    actor_user_id   TEXT,
    actor_subject_type TEXT,
    severity        TEXT NOT NULL DEFAULT 'info',
    correlation_id  TEXT,
    before_state    JSONB,
    after_state     JSONB,
    details         JSONB,
    pushed          BOOLEAN NOT NULL DEFAULT false,
    pushed_at       TIMESTAMPTZ,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS idx_lending_audit_journal_unpushed
    ON lending.audit_journal (created_at) WHERE pushed = false;
ALTER TABLE lending.audit_journal ENABLE ROW LEVEL SECURITY;
ALTER TABLE lending.audit_journal FORCE ROW LEVEL SECURITY;
DROP POLICY IF EXISTS audit_journal_dml ON lending.audit_journal;
CREATE POLICY audit_journal_dml ON lending.audit_journal
    USING (sentin8_context_initialized() AND env_id = sentin8_current_env_id())
    WITH CHECK (sentin8_context_initialized() AND env_id = sentin8_current_env_id());

-- ── Per-service role grants + search_path (F1 - §4.3e) ──────────────────
DO $$
BEGIN
    IF EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'bank8_lending_service') THEN
        ALTER ROLE bank8_lending_service SET search_path = lending, public;
        GRANT USAGE ON SCHEMA lending TO bank8_lending_service;
        GRANT SELECT, INSERT, UPDATE, DELETE ON ALL TABLES IN SCHEMA lending TO bank8_lending_service;
        GRANT USAGE, SELECT ON ALL SEQUENCES IN SCHEMA lending TO bank8_lending_service;
    END IF;
END $$;
