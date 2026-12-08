-- Canonical schema. Every source (Plaid cash/credit, Plaid investments, CSV via Enrich)
-- lands in the same tables. Sign convention in OUR tables is the intuitive one:
--   signed_amount < 0  => money left the account (spending / purchase / buy)
--   signed_amount > 0  => money came in
-- Plaid's own convention is the reverse; the mapping layer flips it exactly once.

CREATE TABLE items (
    item_id                     text PRIMARY KEY,
    institution_id              text,
    institution_name            text,
    access_token_enc            bytea NOT NULL,          -- AES-256-GCM, never plaintext
    cursor                      text,                    -- /transactions/sync cursor
    status                      text NOT NULL DEFAULT 'good',
    last_error                  jsonb,
    historical_update_complete  boolean NOT NULL DEFAULT false,
    recurring_synced            boolean NOT NULL DEFAULT false,
    consent_expiration_time     timestamptz,
    created_at                  timestamptz NOT NULL DEFAULT now(),
    updated_at                  timestamptz NOT NULL DEFAULT now()
);

CREATE TABLE accounts (
    account_id            text PRIMARY KEY,
    item_id               text REFERENCES items(item_id) ON DELETE CASCADE,  -- NULL for CSV accounts
    source                text NOT NULL DEFAULT 'plaid',
    name                  text,
    official_name         text,
    mask                  text,
    type                  text,
    subtype               text,
    currency              text,
    current_balance       numeric(20,4),
    available_balance     numeric(20,4),
    credit_limit          numeric(20,4),
    persistent_account_id text,
    updated_at            timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX accounts_item_idx ON accounts(item_id);

CREATE TABLE balance_history (
    id                bigserial PRIMARY KEY,
    account_id        text NOT NULL,
    current_balance   numeric(20,4),
    available_balance numeric(20,4),
    source            text NOT NULL,          -- 'cached' (/accounts/get) | 'live' (/accounts/balance/get)
    captured_at       timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX balance_history_acct_idx ON balance_history(account_id, captured_at DESC);

CREATE TABLE securities (
    security_id   text PRIMARY KEY,
    name          text,
    ticker        text,
    type          text,
    figi          text,
    currency      text,
    close_price   numeric(24,8),
    raw           jsonb,
    updated_at    timestamptz NOT NULL DEFAULT now()
);

CREATE TABLE holdings (
    account_id        text NOT NULL,
    security_id       text NOT NULL,
    quantity          numeric(30,10),
    cost_basis        numeric(20,4),
    institution_price numeric(24,8),
    institution_value numeric(20,4),
    currency          text,
    as_of             date,
    raw               jsonb,
    updated_at        timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (account_id, security_id)
);

-- One table for cash, credit, investment and imported transactions.
CREATE TABLE transactions (
    txn_id                  text PRIMARY KEY,
    account_id              text NOT NULL,       -- soft reference; account_ids can change (TXN-012)
    source                  text NOT NULL,       -- 'plaid' | 'csv'
    kind                    text NOT NULL,       -- 'cash' | 'credit' | 'investment' | 'imported'
    posted_date             date,
    authorized_date         date,
    signed_amount           numeric(20,4) NOT NULL,
    currency                text,
    name                    text,
    merchant_name           text,
    category_primary        text,                -- personal_finance_category (v2 pinned)
    category_detailed       text,
    category_confidence     text,
    payment_channel         text,
    pending                 boolean NOT NULL DEFAULT false,
    pending_transaction_id  text,
    counterparties          jsonb,
    security_id             text,                -- investment rows
    quantity                numeric(30,10),
    price                   numeric(24,8),
    user_category           text,                -- user edits survive pending -> posted
    user_notes              text,
    raw                     jsonb,
    created_at              timestamptz NOT NULL DEFAULT now(),
    updated_at              timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX transactions_acct_date_idx ON transactions(account_id, posted_date DESC);
CREATE INDEX transactions_date_idx ON transactions(posted_date DESC);
CREATE INDEX transactions_pending_idx ON transactions(pending_transaction_id) WHERE pending_transaction_id IS NOT NULL;

CREATE TABLE liabilities (
    account_id             text PRIMARY KEY,
    kind                   text NOT NULL,        -- credit | mortgage | student | loan | line_of_credit
    next_payment_due_date  date,
    minimum_payment        numeric(20,4),
    last_payment_amount    numeric(20,4),
    last_payment_date      date,
    interest_rate          numeric(12,6),        -- percent; NULL when not provided
    aprs                   jsonb,                -- credit cards: array by apr_type
    is_overdue             boolean,
    raw                    jsonb,
    updated_at             timestamptz NOT NULL DEFAULT now()
);

CREATE TABLE recurring_streams (
    stream_id           text PRIMARY KEY,
    account_id          text NOT NULL,
    direction           text NOT NULL,           -- 'inflow' | 'outflow'
    description         text,
    merchant_name       text,
    frequency           text,
    average_amount      numeric(20,4),           -- signed with OUR convention
    last_amount         numeric(20,4),
    first_date          date,
    last_date           date,
    predicted_next_date date,
    status              text,
    is_active           boolean,
    category_primary    text,
    raw                 jsonb,
    updated_at          timestamptz NOT NULL DEFAULT now()
);

CREATE TABLE link_sessions (
    link_token  text PRIMARY KEY,
    kind        text NOT NULL,                   -- 'new' | 'update'
    item_id     text,
    status      text NOT NULL DEFAULT 'created',
    created_at  timestamptz NOT NULL DEFAULT now()
);

CREATE TABLE webhook_events (
    id            bigserial PRIMARY KEY,
    webhook_type  text,
    webhook_code  text,
    item_id       text,
    received_at   timestamptz NOT NULL DEFAULT now()
);

-- Analysis helpers.
CREATE VIEW v_monthly_spend AS
SELECT date_trunc('month', posted_date)::date AS month,
       COALESCE(user_category, category_primary, 'UNCATEGORIZED') AS category,
       sum(-signed_amount) AS spent
FROM transactions
WHERE kind IN ('cash', 'credit', 'imported')
  AND signed_amount < 0
  AND pending = false
  AND COALESCE(category_primary, '') NOT IN ('TRANSFER_IN', 'TRANSFER_OUT', 'LOAN_PAYMENTS')
GROUP BY 1, 2;

CREATE VIEW v_net_worth_latest AS
SELECT sum(CASE WHEN type IN ('credit', 'loan') THEN -current_balance ELSE current_balance END) AS net_worth
FROM accounts
WHERE current_balance IS NOT NULL;
