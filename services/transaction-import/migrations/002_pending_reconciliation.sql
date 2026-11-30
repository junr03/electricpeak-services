ALTER TABLE transaction_import.transactions
    ADD COLUMN IF NOT EXISTS subcategory TEXT,
    ADD COLUMN IF NOT EXISTS is_extraordinary BOOLEAN NOT NULL DEFAULT false;

CREATE TABLE IF NOT EXISTS transaction_import.pending_reconciliations (
    pending_id BIGINT PRIMARY KEY,
    posted_id BIGINT NOT NULL,
    pending_row JSONB NOT NULL,
    posted_row_before JSONB NOT NULL,
    reconciled_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
