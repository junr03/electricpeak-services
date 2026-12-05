mod canon;
mod config;
mod crypto;
mod enrich;
mod link;
mod plaid;
mod sync;
mod val;
mod webhook;

use anyhow::Result;
use axum::{
    routing::{get, post},
    Router,
};
use clap::{Parser, Subcommand};
use config::Config;
use sqlx::postgres::PgPoolOptions;
use sync::{sync_item, Ctx, Scope};
use tracing::info;

#[derive(Parser)]
#[command(name = "fc", about = "Plaid -> Postgres personal finance compiler")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run the webhook receiver (POST /webhooks/plaid, GET /healthz)
    Serve,
    /// Create a Hosted Link URL for a new bank connection
    Link,
    /// Backup completion path: fetch a finished Hosted Link session and store its Items
    LinkStatus { link_token: String },
    /// Hosted Link in update mode to repair an Item (ITEM_LOGIN_REQUIRED, expiring consent)
    Reconnect {
        #[arg(long)]
        item: String,
    },
    /// Sandbox only: link a test institution without any UI
    SandboxLink {
        #[arg(long, default_value = "ins_109508")]
        institution: String,
        /// sandbox persona, e.g. user_transactions_dynamic
        #[arg(long)]
        username: Option<String>,
    },
    /// List stored Items
    Items,
    /// Reconcile: sync one Item or all of them
    Sync {
        #[arg(long)]
        item: Option<String>,
        #[arg(long)]
        all: bool,
    },
    /// Live balance refresh (billed per call, slow, 30/hour per Item): explicit action only
    RefreshBalance {
        #[arg(long)]
        item: String,
    },
    /// Disconnect an Item at Plaid and delete it locally
    RemoveItem {
        #[arg(long)]
        item: String,
    },
    /// Import a CSV (date,description,amount) and enrich it with Plaid Enrich
    EnrichCsv {
        #[arg(long)]
        file: String,
        #[arg(long)]
        account_name: String,
        /// depository | credit
        #[arg(long, default_value = "depository")]
        account_type: String,
        /// Set when purchases are positive in the CSV (typical for credit cards)
        #[arg(long)]
        positive_is_outflow: bool,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();
    let cli = Cli::parse();
    let cfg = Config::from_env()?;
    let pool = PgPoolOptions::new()
        .max_connections(8)
        .connect(&cfg.database_url)
        .await?;
    sqlx::migrate!("./migrations").run(&pool).await?;
    let plaid = plaid::Plaid::new(&cfg)?;
    let ctx = Ctx::new(cfg, pool, plaid);

    match cli.cmd {
        Cmd::Serve => {
            let app = Router::new()
                .route("/webhooks/plaid", post(webhook::handler))
                .route("/healthz", get(|| async { "ok" }))
                .with_state(ctx.clone());
            let listener = tokio::net::TcpListener::bind(&ctx.cfg.bind).await?;
            info!(addr = %ctx.cfg.bind, webhook = ?ctx.cfg.webhook_url(), "listening");
            axum::serve(listener, app).await?;
        }
        Cmd::Link => {
            if ctx.cfg.webhook_url().is_none() {
                eprintln!("note: PUBLIC_BASE_URL is not set, so Plaid cannot deliver SESSION_FINISHED.\n      After finishing the hosted flow run: fc link-status <link_token>\n");
            }
            let (url, token) = link::create_hosted_link(&ctx).await?;
            println!("Open this URL to connect a bank:\n  {url}\nlink_token (for `link-status`): {token}");
        }
        Cmd::LinkStatus { link_token } => {
            let n = link::poll_link_token(&ctx, &link_token).await?;
            println!("stored {n} item(s) and ran the first sync");
        }
        Cmd::Reconnect { item } => {
            let (url, _t) = link::create_update_link(&ctx, &item).await?;
            println!("Re-authenticate here (no new Item is created):\n  {url}");
        }
        Cmd::SandboxLink {
            institution,
            username,
        } => {
            let id = link::sandbox_link(&ctx, &institution, username.as_deref()).await?;
            println!("sandbox item linked and synced: {id}");
        }
        Cmd::Items => {
            let rows = sqlx::query_as::<_, (String, Option<String>, String, bool)>(
                "SELECT item_id, institution_name, status, historical_update_complete FROM items ORDER BY created_at",
            )
            .fetch_all(&ctx.pool)
            .await?;
            for (id, name, status, hist) in rows {
                println!(
                    "{id}\t{}\t{status}\thistory_complete={hist}",
                    name.unwrap_or_default()
                );
            }
        }
        Cmd::Sync { item, all } => {
            let ids = match (item, all) {
                (Some(i), _) => vec![i],
                (None, true) => ctx.all_item_ids().await?,
                _ => anyhow::bail!("pass --item <id> or --all"),
            };
            for id in ids {
                sync_item(&ctx, &id, Scope::all()).await?;
                println!("synced {id}");
            }
        }
        Cmd::RefreshBalance { item } => {
            sync::refresh_balance(&ctx, &item).await?;
            println!("live balances stored for {item}");
        }
        Cmd::RemoveItem { item } => {
            link::remove_item(&ctx, &item).await?;
            println!("removed {item}");
        }
        Cmd::EnrichCsv {
            file,
            account_name,
            account_type,
            positive_is_outflow,
        } => {
            let n = enrich::import_csv(
                &ctx,
                &file,
                &account_name,
                &account_type,
                !positive_is_outflow,
            )
            .await?;
            println!("imported and enriched {n} transaction(s)");
        }
    }
    Ok(())
}
