# Financial compiler

A Rust application that imports Plaid data into PostgreSQL. The Compose project
contains an application and its dedicated database. Both containers restart after
Docker restarts unless explicitly stopped; Compose still requires an initial
`up` to create them.

Provide `.env` locally with `POSTGRES_PASSWORD`, `PLAID_CLIENT_ID`,
`PLAID_SECRET`, `PLAID_ENV` and `TOKEN_ENCRYPTION_KEY` (64 hex characters).
Optional settings include `PUBLIC_BASE_URL`, `PLAID_REDIRECT_URI`, and `APP_PORT`.
Keep credentials and the encryption key private and retain the key for existing
records. The database volume contains financial data.

For the existing Electricpeak installation, use project name
`financial_compiler` so Compose selects the existing `financial_compiler_pgdata`
volume. Preserve the existing `.env` securely and review it before starting the
stack. Starting the app runs its database migrations and may connect to Plaid.
The change to the Compose file does not itself recreate a missing database
container; an operator must deploy the updated stack separately.
