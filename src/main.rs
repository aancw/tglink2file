use std::{
    collections::{HashMap, HashSet},
    fs::{File, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};

use clap::Parser;
use sanitize_filename::sanitize;
use teloxide::{
    prelude::*,
    types::{ChatId, Message, UserId},
};
use tokio::{fs, process::Command, sync::Mutex as AsyncMutex};
use tracing::{error, info, warn};
use url::Url;

const DEFAULT_DOWNLOAD_DIR: &str = "downloads";
const DEFAULT_ALLOW_LIST_FILE: &str = "allowlist.txt";

#[derive(Parser, Debug)]
#[command(
    name = "tglink2file",
    about = "Telegram bot that downloads shared links via aria2"
)]
struct Args {
    #[arg(short, long, value_name = "DIR", default_value = DEFAULT_DOWNLOAD_DIR)]
    download_dir: PathBuf,
    #[arg(short = 'a', long, value_name = "FILE", default_value = DEFAULT_ALLOW_LIST_FILE)]
    allowlist: PathBuf,
    #[arg(short, long, value_name = "FILE")]
    log_file: PathBuf,
}

#[derive(Debug, Clone)]
struct AppConfig {
    download_dir: PathBuf,
    allowlist_path: PathBuf,
}

#[derive(Debug, Clone)]
struct PendingDownload {
    url: Url,
    filename: String,
}

#[derive(Debug, Clone)]
enum DownloadInstruction {
    AutoRename { base_name: String },
    OverwriteExisting { filename: String },
}

#[derive(Debug)]
enum PendingDecision {
    None,
    AwaitingResponse,
    Overwrite(PendingDownload),
    SaveNew(PendingDownload),
}

#[tokio::main]
async fn main() {
    dotenvy::dotenv().ok();
    let args = Args::parse();

    if let Err(err) = init_logging(&args.log_file) {
        eprintln!(
            "Failed to initialize logging at {}: {err}",
            args.log_file.display()
        );
        return;
    }

    let config = Arc::new(AppConfig {
        download_dir: args.download_dir,
        allowlist_path: args.allowlist,
    });

    info!(
        download_dir = %config.download_dir.display(),
        allowlist = %config.allowlist_path.display(),
        log_file = %args.log_file.display(),
        "Configuration loaded"
    );

    if let Err(err) = ensure_aria2_installed().await {
        error!(
            "aria2c is required: {err}. Please install aria2 (https://aria2.github.io/) and run the bot again."
        );
        return;
    }

    if let Err(err) = ensure_allow_list_file(&config.allowlist_path) {
        error!(
            "Failed to prepare allow list at {}: {err}",
            config.allowlist_path.display()
        );
        return;
    }

    let bot = Bot::from_env();
    let allowed_users = match load_allow_list(&config.allowlist_path).await {
        Ok(list) if !list.is_empty() => {
            info!(count = list.len(), "Allow list loaded");
            Arc::new(list)
        }
        Ok(_) => {
            error!(
                "Allow list is empty—no users can access the bot. Add user IDs to {}.",
                config.allowlist_path.display()
            );
            return;
        }
        Err(err) => {
            error!(
                "Failed to load allow list from {}: {err}",
                config.allowlist_path.display()
            );
            return;
        }
    };

    let pending_downloads = Arc::new(AsyncMutex::new(HashMap::new()));

    println!("tglink2file bot is running...");

    let dispatcher = teloxide::repl(bot, move |bot: Bot, msg: Message| {
        let allowed_users = Arc::clone(&allowed_users);
        let config = Arc::clone(&config);
        let pending_downloads = Arc::clone(&pending_downloads);
        async move {
            let sender_id = match msg.from() {
                Some(user) => user.id,
                None => {
                    bot.send_message(
                        msg.chat.id,
                        "Cannot determine your Telegram ID; access denied.",
                    )
                    .await?;
                    return Ok(());
                }
            };

            if !allowed_users.contains(&sender_id) {
                bot.send_message(msg.chat.id, "Access denied. You are not on the allow list.")
                    .await?;
                warn!(user_id = sender_id.0, "Blocked unauthorized access attempt");
                return Ok(());
            }

            if let Some(text) = msg.text() {
                let trimmed = text.trim();

                if let Ok(url) = Url::parse(trimmed) {
                    {
                        let mut pending = pending_downloads.lock().await;
                        pending.remove(&sender_id);
                    }

                    let filename = derive_filename(&url);
                    let desired_path = config.download_dir.join(&filename);
                    match fs::try_exists(&desired_path).await {
                        Ok(true) => {
                            {
                                let mut pending = pending_downloads.lock().await;
                                pending.insert(
                                    sender_id,
                                    PendingDownload {
                                        url: url.clone(),
                                        filename: filename.clone(),
                                    },
                                );
                            }
                            info!(
                                user_id = sender_id.0,
                                filename = %filename,
                                "Awaiting overwrite confirmation"
                            );
                            bot.send_message(
                                msg.chat.id,
                                format!(
                                    "File '{filename}' already exists. Reply 'yes' to overwrite it or 'no' to save with a new name."
                                ),
                            )
                            .await?;
                        }
                        Ok(false) => {
                            trigger_download(
                                &bot,
                                msg.chat.id,
                                sender_id,
                                &url,
                                &config.download_dir,
                                DownloadInstruction::AutoRename {
                                    base_name: filename,
                                },
                            )
                            .await?;
                        }
                        Err(err) => {
                            error!(
                                user_id = sender_id.0,
                                filename = %filename,
                                "Failed to inspect download directory: {err}"
                            );
                            bot.send_message(
                                msg.chat.id,
                                format!("Cannot access download directory: {}", err),
                            )
                            .await?;
                        }
                    }
                } else {
                    let decision = {
                        let mut pending = pending_downloads.lock().await;
                        if pending.contains_key(&sender_id) {
                            let lower = trimmed.to_ascii_lowercase();
                            if lower == "yes" || lower == "y" {
                                PendingDecision::Overwrite(
                                    pending.remove(&sender_id).expect("pending removed"),
                                )
                            } else if lower == "no" || lower == "n" {
                                PendingDecision::SaveNew(
                                    pending.remove(&sender_id).expect("pending removed"),
                                )
                            } else {
                                PendingDecision::AwaitingResponse
                            }
                        } else {
                            PendingDecision::None
                        }
                    };

                    match decision {
                        PendingDecision::Overwrite(pending) => {
                            trigger_download(
                                &bot,
                                msg.chat.id,
                                sender_id,
                                &pending.url,
                                &config.download_dir,
                                DownloadInstruction::OverwriteExisting {
                                    filename: pending.filename,
                                },
                            )
                            .await?;
                        }
                        PendingDecision::SaveNew(pending) => {
                            trigger_download(
                                &bot,
                                msg.chat.id,
                                sender_id,
                                &pending.url,
                                &config.download_dir,
                                DownloadInstruction::AutoRename {
                                    base_name: pending.filename,
                                },
                            )
                            .await?;
                        }
                        PendingDecision::AwaitingResponse => {
                            bot.send_message(
                                msg.chat.id,
                                "Please reply 'yes' to overwrite or 'no' to save with a new name.",
                            )
                            .await?;
                        }
                        PendingDecision::None => {
                            bot.send_message(
                                msg.chat.id,
                                "Send a valid http(s) link so I can download it.",
                            )
                            .await?;
                        }
                    }
                }
            } else {
                bot.send_message(msg.chat.id, "I only understand plain text links.")
                    .await?;
            }

            Ok(())
        }
    });

    tokio::pin!(dispatcher);

    tokio::select! {
        _ = tokio::signal::ctrl_c() => {
            println!("Ctrl+C received, shutting down tglink2file...");
            info!("Shutdown requested via Ctrl+C");
        }
        _ = &mut dispatcher => {
            println!("Dispatcher finished.");
            info!("Dispatcher future completed");
        }
    }
}

async fn download_with_aria2(
    url: &Url,
    download_dir: &Path,
    instruction: DownloadInstruction,
) -> Result<PathBuf, Box<dyn std::error::Error + Send + Sync>> {
    ensure_download_dir(download_dir).await?;
    let (output_path, allow_overwrite) = match instruction {
        DownloadInstruction::AutoRename { base_name } => {
            (allocate_output_path(download_dir, &base_name).await?, false)
        }
        DownloadInstruction::OverwriteExisting { filename } => (download_dir.join(filename), true),
    };

    let mut command = Command::new("aria2c");
    command
        .arg("--dir")
        .arg(download_dir.as_os_str())
        .arg("--out")
        .arg(output_path.file_name().unwrap())
        .arg("--auto-file-renaming=false")
        .arg("--quiet=true")
        .arg("--console-log-level=warn")
        .arg("--summary-interval=0")
        .arg(url.as_str());

    if allow_overwrite {
        command.arg("--allow-overwrite=true");
    }

    let status = command.status().await?;

    if !status.success() {
        return Err(format!(
            "aria2c exited with status {}",
            status
                .code()
                .map(|code| code.to_string())
                .unwrap_or_else(|| "unknown".into())
        )
        .into());
    }

    Ok(output_path)
}

async fn trigger_download(
    bot: &Bot,
    chat_id: ChatId,
    user_id: UserId,
    url: &Url,
    download_dir: &Path,
    instruction: DownloadInstruction,
) -> ResponseResult<()> {
    info!(user_id = user_id.0, url = url.as_str(), "Starting download");
    bot.send_message(chat_id, "Downloading your link via aria2...")
        .await?;
    match download_with_aria2(url, download_dir, instruction).await {
        Ok(path) => {
            info!(
                user_id = user_id.0,
                url = url.as_str(),
                saved_to = %path.display(),
                "Download completed"
            );
            bot.send_message(chat_id, "Download completed.").await?;
        }
        Err(err) => {
            error!(
                user_id = user_id.0,
                url = url.as_str(),
                "Failed to download: {err}"
            );
            bot.send_message(chat_id, format!("Failed to download: {}", err))
                .await?;
        }
    }
    Ok(())
}

async fn ensure_download_dir(dir: &Path) -> Result<(), std::io::Error> {
    fs::create_dir_all(dir).await
}

fn derive_filename(url: &Url) -> String {
    let raw = url
        .path_segments()
        .and_then(|segments| segments.filter(|segment| !segment.is_empty()).last())
        .map(|segment| segment.to_string())
        .filter(|name| !name.trim().is_empty())
        .unwrap_or_else(fallback_name);

    let sanitized = sanitize(&raw);
    if sanitized.is_empty() {
        fallback_name()
    } else {
        sanitized
    }
}

fn fallback_name() -> String {
    format!("download_{}", timestamp_suffix())
}

fn timestamp_suffix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or_else(|_| 0)
}

async fn ensure_aria2_installed() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    match Command::new("aria2c")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await
    {
        Ok(status) if status.success() => Ok(()),
        Ok(_) => Err("aria2c binary responded with an error".into()),
        Err(err) => Err(format!("aria2c not found: {}", err).into()),
    }
}

async fn load_allow_list(
    path: &Path,
) -> Result<HashSet<UserId>, Box<dyn std::error::Error + Send + Sync>> {
    let contents = fs::read_to_string(path).await?;
    let mut allowed = HashSet::new();

    for (idx, line) in contents.lines().enumerate() {
        let trimmed = line.split('#').next().unwrap_or("").trim();
        if trimmed.is_empty() {
            continue;
        }

        let id: u64 = trimmed.parse().map_err(|err| {
            format!(
                "Invalid user id '{trimmed}' on line {} in {}: {err}",
                idx + 1,
                path.display()
            )
        })?;
        allowed.insert(UserId(id));
    }

    Ok(allowed)
}

async fn allocate_output_path(dir: &Path, base_name: &str) -> Result<PathBuf, std::io::Error> {
    let (stem, ext_suffix) = split_name(base_name);
    let mut counter = 0u32;

    loop {
        let candidate = if counter == 0 {
            base_name.to_string()
        } else {
            format!("{stem}_{counter}{ext_suffix}")
        };
        let candidate_path = dir.join(&candidate);
        if !fs::try_exists(&candidate_path).await? {
            return Ok(candidate_path);
        }
        counter += 1;
    }
}

fn split_name(base_name: &str) -> (String, String) {
    let path = Path::new(base_name);
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(base_name)
        .to_string();
    let ext_suffix = path
        .extension()
        .and_then(|s| s.to_str())
        .map(|ext| format!(".{}", ext))
        .unwrap_or_default();
    (stem, ext_suffix)
}

fn init_logging(path: &Path) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }

    let file = OpenOptions::new().create(true).append(true).open(path)?;
    let writer = Arc::new(Mutex::new(file));

    tracing_subscriber::fmt()
        .with_writer(move || SharedWriter {
            file: Arc::clone(&writer),
        })
        .with_ansi(false)
        .with_target(false)
        .init();
    Ok(())
}

struct SharedWriter {
    file: Arc<Mutex<File>>,
}

impl Write for SharedWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut guard = self.file.lock().expect("log mutex poisoned");
        guard.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        let mut guard = self.file.lock().expect("log mutex poisoned");
        guard.flush()
    }
}

fn ensure_allow_list_file(path: &Path) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }

    if !path.exists() {
        File::create(path)?;
    }

    Ok(())
}
