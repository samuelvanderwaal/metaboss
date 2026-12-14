use super::*;

use crate::cache::{run_batch, BatchConfig, BatchInput};
use crate::{derive::derive_metadata_pda, errors::ActionError, parse::parse_solana_config};
use crate::{parse::parse_keypair, snapshot::get_mint_accounts};
use metaboss_lib::{
    data::Priority,
    unverify::{unverify_collection_ix, UnverifyCollectionArgs},
    update::{update_asset_ix, UpdateAssetArgs, V1UpdateArgs},
    verify::{verify_collection_ix, VerifyCollectionArgs},
};
use mpl_token_metadata::types::CollectionToggle;
use solana_sdk::{
    signature::{Keypair, Signature},
    signer::Signer,
    transaction::Transaction,
};
use std::path::PathBuf;

pub struct MigrateArgs {
    pub client: RpcClient,
    pub async_client: AsyncRpcClient,
    pub keypair: Option<String>,
    pub mint_address: String,
    pub candy_machine_id: Option<String>,
    pub mint_list: Option<String>,
    pub cache_file: Option<String>,
    pub retries: u8,
    pub rate_limit: usize,
    pub output_file: Option<String>,
}

async fn set_and_verify(
    client: Arc<RpcClient>,
    authority_keypair: Arc<Keypair>,
    nft_mint: String,
    collection_mint: String,
    is_delegate: bool,
) -> Result<Signature, ActionError> {
    let nft_mint_pubkey = Pubkey::from_str(&nft_mint)
        .map_err(|e| ActionError::ActionFailed(nft_mint.clone(), format!("invalid mint: {e}")))?;
    let nft_metadata_pubkey = derive_metadata_pda(&nft_mint_pubkey);
    let collection_mint_pubkey = Pubkey::from_str(&collection_mint).map_err(|e| {
        ActionError::ActionFailed(nft_mint.clone(), format!("invalid collection mint: {e}"))
    })?;

    let mut instructions = Vec::new();

    // Whether or not it is a sized collection, if it is a verified collection item,
    // we need to unverify it before we can set it.
    let nft_md_account = client
        .get_account_data(&nft_metadata_pubkey)
        .map_err(|e| ActionError::ActionFailed(nft_mint.clone(), e.to_string()))?;
    let nft_metadata = <Metadata as BorshDeserialize>::deserialize(&mut nft_md_account.as_slice())
        .map_err(|e| ActionError::ActionFailed(nft_mint.clone(), e.to_string()))?;

    if let Some(current_collection) = nft_metadata.collection {
        if current_collection.verified {
            let current_collection_mint = current_collection.key;

            let unverify_args = UnverifyCollectionArgs::V1 {
                authority: &authority_keypair,
                mint: nft_mint.clone(),
                collection_mint: current_collection_mint,
                is_delegate,
            };

            // This instruction handles both the case where the collection NFT exists and the case where it doesn't.
            let ix = unverify_collection_ix(&client, unverify_args)
                .map_err(|e| ActionError::ActionFailed(nft_mint.clone(), e.to_string()))?;
            instructions.push(ix);
        }
    }

    // Add update instruction to set the collection.
    // Token Metadata UpdateArgs enum.
    let update_args = V1UpdateArgs {
        collection: CollectionToggle::Set(MdCollection {
            key: collection_mint_pubkey,
            verified: false,
        }),
        ..Default::default()
    };

    let update_ix = update_asset_ix(
        &client,
        UpdateAssetArgs::V1 {
            authority: &authority_keypair,
            mint: nft_mint.clone(),
            payer: None,
            token: None::<String>,
            delegate_record: None::<String>, // Not supported yet in update.
            update_args,
            priority: Priority::None,
        },
    )
    .map_err(|e| ActionError::ActionFailed(nft_mint.clone(), e.to_string()))?;

    instructions.push(update_ix);

    // Add verify instruction to verify the collection.
    let verify_args = VerifyCollectionArgs::V1 {
        authority: &authority_keypair,
        mint: nft_mint.clone(),
        collection_mint,
        is_delegate,
    };

    // This instruction handles both the case where the collection NFT exists and the case where it doesn't.
    let verify_ix = verify_collection_ix(&client, verify_args)
        .map_err(|e| ActionError::ActionFailed(nft_mint.clone(), e.to_string()))?;

    instructions.push(verify_ix);

    let recent_blockhash = client
        .get_latest_blockhash()
        .map_err(|e| ActionError::ActionFailed(nft_mint.clone(), e.to_string()))?;

    let tx = Transaction::new_signed_with_payer(
        &instructions,
        Some(&authority_keypair.pubkey()),
        &[&*authority_keypair],
        recent_blockhash,
    );

    let sig = client
        .send_and_confirm_transaction(&tx)
        .map_err(|e| ActionError::ActionFailed(nft_mint.clone(), e.to_string()))?;

    Ok(sig)
}

pub async fn migrate_collection(args: MigrateArgs) -> AnyResult<()> {
    if args.candy_machine_id.is_some() && args.mint_list.is_some() {
        return Err(anyhow!(
            "Please specify either a candy machine id or an mint_list file, but not both."
        ));
    }

    if args.cache_file.is_some() && (args.candy_machine_id.is_some() || args.mint_list.is_some()) {
        return Err(anyhow!(
            "Cannot use cache option with either a candy machine id or an mint_list file."
        ));
    }

    // Check the collection mint once here rather than failing every item on it.
    Pubkey::from_str(&args.mint_address)
        .map_err(|e| anyhow!("Invalid collection mint {}: {e}", args.mint_address))?;

    let solana_opts = parse_solana_config();
    let keypair = Arc::new(parse_keypair(args.keypair, solana_opts));

    let input = if let Some(candy_machine_id) = args.candy_machine_id {
        println!("Using candy machine id to fetch mint list. . .");
        BatchInput::from_mints(get_mint_accounts(
            &args.client,
            &Some(candy_machine_id),
            0,
            None,
            false,
            true,
            false,
        )?)
    } else if let Some(mint_list) = args.mint_list {
        let f = File::open(mint_list)?;
        BatchInput::from_mints(serde_json::from_reader(f)?)
    } else if let Some(cache_path) = args.cache_file {
        BatchInput::resume(cache_path)?
    } else {
        return Err(anyhow!(
            "Please specify either a candy machine id or an mint_list file."
        ));
    };

    let config = BatchConfig {
        name: "migrate".to_string(),
        rate_limit: args.rate_limit,
        retries: args.retries,
        output_file: args.output_file.map(PathBuf::from),
    };

    let client = Arc::new(args.client);
    let collection_mint = args.mint_address;

    run_batch(input, config, move |mint| {
        let client = Arc::clone(&client);
        let keypair = Arc::clone(&keypair);
        let collection_mint = collection_mint.clone();
        async move {
            set_and_verify(client, keypair, mint, collection_mint, false)
                .await
                .map(|_| ())
        }
    })
    .await?;

    Ok(())
}
