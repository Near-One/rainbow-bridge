use std::str::FromStr;
use std::time::Duration;

use crate::constants::protocol::SLOTS_PER_EPOCH;
use crate::{BeaconClient, ContractClient, ExecutionClient};
use color_eyre::Result;
use eth_types::BlockHeader;
use eth_types::eth2::LightClientUpdate;
use eth2_utility::consensus::NetworkConfig;
use eth2_utility::types::{ClientMode, InitInput};
use near_crypto::{InMemorySigner, SecretKey};
use tokio::sync::OnceCell;
use tokio::time::sleep;
use tracing::{debug, error, info, warn};

use crate::config::Config;
use crate::legacy;

#[derive(Debug)]
pub enum RelayResult {
    Submitted,
    Skipped,
    Failed(color_eyre::Report),
}

pub struct EthRelayer {
    beacon_client: BeaconClient,
    execution_client: ExecutionClient,
    near_client: ContractClient,
    config: Config,
    // LEGACY(0.7): contract version is checked once per process, remove with `legacy.rs`
    is_legacy_contract: OnceCell<bool>,
}

impl EthRelayer {
    pub async fn new(config: Config) -> Result<Self> {
        let beacon_client = BeaconClient::new(&config.beacon.endpoint)?;
        let execution_client = ExecutionClient::from_config(&config.execution)?;
        let near_client = Self::create_near_client(&config).await?;

        Ok(Self {
            beacon_client,
            execution_client,
            near_client,
            config,
            is_legacy_contract: OnceCell::new(),
        })
    }

    /// Allow injecting clients for tests
    pub fn with_clients(
        beacon_client: BeaconClient,
        execution_client: ExecutionClient,
        near_client: ContractClient,
        config: Config,
    ) -> Self {
        Self {
            beacon_client,
            execution_client,
            near_client,
            config,
            is_legacy_contract: OnceCell::new(),
        }
    }

    async fn create_near_client(config: &Config) -> Result<ContractClient> {
        let secret_key: SecretKey = config.near.secret_key.trim().parse()?;
        let (eth_light_client_account_id, signer_account_id) = config.parse_near_accounts()?;
        let signer = InMemorySigner::from_secret_key(signer_account_id, secret_key);
        let client = near_fetch::Client::new(&config.near.endpoint);

        Ok(ContractClient::new(
            eth_light_client_account_id,
            signer,
            client,
            config.relayer.clone(),
            config.near.timeout_secs,
        ))
    }

    pub async fn run(&self) -> Result<()> {
        info!("🚀 Starting ETH to NEAR relayer");

        for iteration in 1.. {
            if self
                .config
                .relayer
                .max_iterations
                .is_some_and(|max| iteration > max)
            {
                info!("Reached maximum iterations, stopping");
                break;
            }

            info!("=== Relay Loop {} ===", iteration);

            let result = self.run_iteration().await;
            let sleep_secs = match &result {
                RelayResult::Submitted => {
                    info!("✅ Operation completed");
                    self.config.relayer.submission_sleep_secs
                }
                RelayResult::Skipped => {
                    info!("⏭️ No work to do");
                    self.config.relayer.sync_sleep_secs
                }
                RelayResult::Failed(e) => {
                    error!("❌ Error: {}", e);
                    self.config.relayer.sync_sleep_secs
                }
            };

            sleep(Duration::from_secs(sleep_secs)).await;
        }
        Ok(())
    }

    pub async fn run_job(&self) -> Result<()> {
        info!("🚀 Starting ETH to NEAR relayer job (single execution)");

        let result = self.run_iteration().await;
        match &result {
            RelayResult::Submitted => {
                info!("✅ Job completed successfully");
            }
            RelayResult::Skipped => {
                info!("⏭️ Job completed, no work to do");
            }
            RelayResult::Failed(e) => {
                error!("❌ Job failed: {}", e);
                return Err(color_eyre::eyre::eyre!("Job execution failed: {}", e));
            }
        }

        Ok(())
    }

    pub async fn init_eth_client(&self) -> Result<()> {
        let init_update: LightClientUpdate =
            serde_json::from_reader(std::fs::File::open(&self.config.init.init_update)?)?;
        let first_update: LightClientUpdate =
            serde_json::from_reader(std::fs::File::open(&self.config.init.first_update)?)?;
        let headers: Vec<BlockHeader> =
            serde_json::from_reader(std::fs::File::open(&self.config.init.headers)?)?;

        let init_input = InitInput {
            network: eth2_utility::consensus::Network::from_str(&self.config.init.network)
                .map_err(|err| color_eyre::eyre::eyre!("Incorrect network name: {err:?}"))?,
            finalized_execution_header: headers[0].clone(),
            finalized_beacon_header: first_update.finalized_header.clone().into(),
            current_sync_committee: init_update
                .next_sync_committee
                .ok_or_else(|| color_eyre::eyre::eyre!("Missing sync committee in init update"))?,
            next_sync_committee: first_update
                .next_sync_committee
                .ok_or_else(|| color_eyre::eyre::eyre!("Missing sync committee in first update"))?,
            validate_updates: true,
            verify_bls_signatures: true,
            hashes_gc_threshold: self.config.init.hashes_gc_threshold,
            trusted_signer: None,
        };

        self.near_client
            .init_contract(init_input)
            .await
            .map_err(Into::into)
    }

    async fn run_iteration(&self) -> RelayResult {
        // Early return pattern - convert all errors to RelayResult::Error
        let mode = match self.get_mode_if_synced().await {
            Ok(mode) => mode,
            Err(e) => return RelayResult::Failed(e),
        };

        let result = match mode {
            ClientMode::SubmitLightClientUpdate => {
                info!("📡 Light Client Update Mode");
                self.try_submit_light_client_update().await
            }
            ClientMode::SubmitHeader => {
                info!("🔗 Submit Header Mode");
                self.try_submit_headers().await
            }
        };

        result.unwrap_or_else(RelayResult::Failed)
    }

    async fn get_mode_if_synced(&self) -> Result<ClientMode> {
        if self.beacon_client.is_syncing().await? {
            info!("⏳ Beacon node is syncing, waiting...");
            return Err(color_eyre::eyre::eyre!("Beacon node is syncing"));
        }
        info!("✅ All clients are synchronized");
        self.near_client.get_client_mode().await
    }

    async fn try_submit_light_client_update(&self) -> Result<RelayResult> {
        if self.config.relayer.dry_run {
            info!("🧪 DRY RUN: Would submit light client update");
            return Ok(RelayResult::Submitted);
        }

        let near_slot = self.near_client.get_finalized_beacon_block_slot().await?;
        let eth_slot = self.beacon_client.get_last_finalized_slot().await?;
        info!("Finalized slots - NEAR: {}, ETH: {}", near_slot, eth_slot);

        if !self.should_update(near_slot, eth_slot) {
            debug!(
                "No update needed: ETH slot {} <= NEAR slot {} or insufficient difference",
                eth_slot, near_slot
            );
            return Ok(RelayResult::Skipped);
        }

        // LEGACY(0.7): contracts before 0.8.0 take the pre-Gloas format, remove with `legacy.rs`
        if self.is_legacy_contract().await? {
            let update: legacy::LightClientUpdate =
                self.fetch_update_for_slots(near_slot, eth_slot).await?;
            self.near_client.submit_light_client_update(update).await?;
            return Ok(RelayResult::Submitted);
        }

        let update: LightClientUpdate = self.fetch_update_for_slots(near_slot, eth_slot).await?;

        // Pre-check the finalized header with the same logic as the contract. Around a fork the
        // finalized header may not be supported yet (e.g. pre-Gloas header in Gloas format),
        // so wait until the finalized header moves to the new fork instead of wasting gas.
        let network = self.near_client.get_network().await?;
        if !NetworkConfig::new(&network).is_valid_light_client_header(&update.finalized_header) {
            warn!(
                "⏳ Finalized header at slot {} is not accepted by the contract yet, waiting",
                update.finalized_header.beacon.slot
            );
            return Ok(RelayResult::Skipped);
        }

        self.near_client.submit_light_client_update(update).await?;

        Ok(RelayResult::Submitted)
    }

    async fn try_submit_headers(&self) -> Result<RelayResult> {
        if self.config.relayer.dry_run {
            info!("🧪 DRY RUN: Would submit execution headers");
            return Ok(RelayResult::Submitted);
        }

        let finalized_block = self.near_client.get_last_block_number().await?;
        let high_block = self.get_max_block().await?;
        let low_block = finalized_block + 1;

        if high_block < low_block {
            debug!(
                "No blocks to submit (finalized: {}, high: {})",
                finalized_block, high_block
            );
            return Ok(RelayResult::Skipped);
        }

        let fetch_end = high_block;
        let fetch_start = high_block
            .saturating_sub(self.config.relayer.max_headers_per_loop as u64 - 1)
            .max(low_block);

        info!(
            "Fetching {} execution headers for blocks {} to {}",
            fetch_end - fetch_start + 1,
            fetch_start,
            fetch_end
        );

        let mut headers = self
            .execution_client
            .fetch_block_range(fetch_start..=fetch_end)
            .await?;

        if headers.is_empty() {
            warn!(
                "No headers fetched for range {}..={}",
                fetch_start, fetch_end
            );
            return Ok(RelayResult::Skipped);
        }

        info!("Fetched {} headers, submitting to NEAR", headers.len());
        headers.reverse();

        // LEGACY(0.7): contracts before 0.8.0 take the pre-Amsterdam format, remove with `legacy.rs`
        if self.is_legacy_contract().await? {
            let headers = legacy::to_legacy_headers(&headers)?;
            self.near_client.submit_execution_headers(&headers).await?;
            return Ok(RelayResult::Submitted);
        }

        self.near_client.submit_execution_headers(&headers).await?;

        Ok(RelayResult::Submitted)
    }

    // LEGACY(0.7): remove with `legacy.rs`
    async fn is_legacy_contract(&self) -> Result<bool> {
        self.is_legacy_contract
            .get_or_try_init(|| legacy::is_legacy_contract(&self.near_client))
            .await
            .copied()
    }

    async fn fetch_update_for_slots<T: serde::de::DeserializeOwned>(
        &self,
        near_slot: u64,
        eth_slot: u64,
    ) -> Result<T> {
        let near_period = BeaconClient::get_period_for_slot(near_slot);
        let eth_period = BeaconClient::get_period_for_slot(eth_slot);

        if eth_period == near_period {
            self.beacon_client.fetch_finality_update().await
        } else {
            self.beacon_client
                .fetch_period_update(near_period + 1)
                .await
        }
    }

    fn should_update(&self, near_slot: u64, eth_slot: u64) -> bool {
        eth_slot > near_slot
            && (eth_slot - near_slot)
                >= (SLOTS_PER_EPOCH * self.config.relayer.update_interval_epochs)
    }

    async fn get_max_block(&self) -> Result<u64> {
        match self.near_client.get_unfinalized_tail_block_number().await? {
            Some(tail) => Ok(tail - 1),
            None => {
                // Since Gloas (ePBS) the execution payload is no longer part of the beacon block,
                // so the block is looked up by the finalized execution block hash instead
                let block_hash = self
                    .near_client
                    .get_finalized_beacon_block_header()
                    .await?
                    .execution_block_hash;
                let header = self
                    .execution_client
                    .fetch_block_header_by_hash(block_hash)
                    .await?
                    .ok_or_else(|| {
                        color_eyre::eyre::eyre!(
                            "Finalized execution block {:?} not found",
                            block_hash
                        )
                    })?;
                Ok(header.number)
            }
        }
    }
}
