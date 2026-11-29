use clap::{Parser, Subcommand};
use std::path::PathBuf;
use vm_auxiliary::manager::over_ssh;
use vm_auxiliary::name::Name;
use vm_auxiliary::proto::Mode;
use vm_auxiliary::{client, host};

#[derive(Parser)]
#[command(
    name = "isolated-vm-auxiliary",
    after_help = "Start with the connect command the auxiliary's launch printed. Share the \
                  source with `share` before a build there, and read its outputs from a folder \
                  of the auxiliary's machine with `mount-from`. `list` shows what is connected \
                  and shared. When the work there is done, `unshare` withdraws one share and \
                  `disconnect` withdraws everything.\n\n\
                  `isolated-vm-auxiliary <command> --help` says how each command works and when \
                  to use it."
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    Connect {
        #[arg(long)]
        target: String,
        #[arg(long)]
        name: Name,
        #[arg(long)]
        ssh_pubkey: Option<PathBuf>,
    },
    Share {
        #[arg(long)]
        name: Name,
        #[arg(long)]
        path: PathBuf,
        #[arg(long, value_enum)]
        mode: Mode,
    },
    MountFrom {
        #[arg(long)]
        name: Name,
        #[arg(long)]
        path: String,
        #[arg(long, value_enum)]
        mode: Mode,
    },
    List {
        #[arg(long)]
        name: Option<Name>,
    },
    Unshare {
        #[arg(long)]
        name: Name,
        #[arg(long)]
        path: PathBuf,
    },
    Disconnect {
        #[arg(long)]
        name: Name,
    },
    Proxy {
        #[arg(long)]
        name: Name,
    },
    #[command(hide = true)]
    Mount,
    #[command(hide = true)]
    Unmount,
    #[command(hide = true)]
    Mounts,
    #[command(hide = true)]
    Export,
    #[command(hide = true)]
    Unexport,
    #[command(hide = true)]
    Exports,
    #[command(hide = true)]
    Relay,
    #[command(hide = true)]
    Serve,
}

fn main() {
    let result = match Cli::parse().command {
        Command::Connect {
            target,
            name,
            ssh_pubkey,
        } => client::connect(&target, &name, ssh_pubkey.as_deref()),
        Command::Share { name, path, mode } => client::share(&name, &path, mode),
        Command::MountFrom { name, path, mode } => client::mount_from(&name, &path, mode),
        Command::List { name } => client::list(name.as_ref()),
        Command::Unshare { name, path } => client::unshare(&name, &path),
        Command::Disconnect { name } => client::disconnect(&name),
        Command::Proxy { name } => client::proxy(&name),
        Command::Mount => answered(over_ssh::answer_mount()),
        Command::Unmount => answered(over_ssh::answer_unmount()),
        Command::Mounts => answered(over_ssh::answer_mounts()),
        Command::Export => answered(over_ssh::answer_export()),
        Command::Unexport => answered(over_ssh::answer_unexport()),
        Command::Exports => answered(over_ssh::answer_exports()),
        Command::Relay => answered(over_ssh::answer_relay()),
        Command::Serve => host::local::serve(),
    };
    if let Err(error) = result {
        eprintln!("isolated-vm-auxiliary: {error}");
        std::process::exit(1);
    }
}

fn answered(result: std::io::Result<()>) -> Result<(), String> {
    result.map_err(|error| error.to_string())
}
