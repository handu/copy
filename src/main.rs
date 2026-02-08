use std::ffi::OsString;
use std::fs::{self, File, Metadata};
use std::io::{self, Read, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Component, Path, PathBuf};

use clap::Parser;
use filetime::{FileTime, set_file_times};
use indicatif::{ProgressBar, ProgressStyle};

#[derive(Parser, Debug)]
#[command(
    name = "copy",
    about = "Copy files and directories with progress",
    version
)]
struct Args {
    #[arg(short = 'a', help = "Archive mode (recursive and preserve metadata)")]
    archive: bool,
    #[arg(short = 'r', help = "Copy directories recursively")]
    recursive: bool,
    #[arg(short = 'f', long = "force", help = "Overwrite destination files")]
    force: bool,
    #[arg(
        short = 'i',
        long = "interactive",
        help = "Prompt before overwrite",
        conflicts_with_all = ["force", "no_clobber"]
    )]
    interactive: bool,
    #[arg(
        short = 'n',
        long = "no-clobber",
        help = "Do not overwrite an existing file",
        conflicts_with_all = ["force", "interactive"]
    )]
    no_clobber: bool,
    #[arg(short = 'v', long = "verbose", help = "Explain what is being done")]
    verbose: bool,
    #[arg(long = "parents", help = "Use full source file name under destination")]
    parents: bool,
    #[arg(
        short = 'L',
        long = "dereference",
        help = "Always follow symbolic links",
        conflicts_with_all = ["no_dereference", "no_dereference_links"]
    )]
    dereference: bool,
    #[arg(
        short = 'P',
        long = "no-dereference",
        help = "Never follow symbolic links",
        conflicts_with_all = ["dereference", "no_dereference_links"]
    )]
    no_dereference: bool,
    #[arg(
        short = 'd',
        help = "Never follow symbolic links",
        conflicts_with_all = ["dereference", "no_dereference"]
    )]
    no_dereference_links: bool,
    #[arg(
        long = "remove-destination",
        help = "Remove each existing destination file before attempting to open it"
    )]
    remove_destination: bool,
    #[arg(short = 'p', help = "Show progress as percentage")]
    percent: bool,
    #[arg(required = true, num_args = 2.., value_name = "SOURCE... DEST")]
    paths: Vec<PathBuf>,
}

#[derive(Clone, Copy)]
struct Options {
    recursive: bool,
    archive: bool,
    overwrite_mode: OverwriteMode,
    verbose: bool,
    parents: bool,
    symlink_mode: SymlinkMode,
    remove_destination: bool,
}

#[derive(Clone, Copy)]
enum OverwriteMode {
    Default,
    Interactive,
    NoClobber,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SymlinkMode {
    Follow,
    NoDereference,
}

enum Operation {
    CreateDir {
        dst: PathBuf,
    },
    PreserveDirMetadata {
        src_meta: Metadata,
        dst: PathBuf,
    },
    CopyFile {
        src: PathBuf,
        dst: PathBuf,
        src_meta: Metadata,
    },
    CopySymlink {
        src: PathBuf,
        dst: PathBuf,
    },
}

fn main() {
    if let Err(err) = run() {
        eprintln!("copy: {err}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    if std::env::args().any(|arg| arg == "--version" || arg == "-V") {
        println!("{}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }

    let args = Args::parse();
    let opts = Options {
        recursive: args.recursive || args.archive,
        archive: args.archive,
        overwrite_mode: overwrite_mode_from_args(&args),
        verbose: args.verbose,
        parents: args.parents,
        symlink_mode: symlink_mode_from_args(&args),
        remove_destination: args.remove_destination,
    };

    let (sources, dest) = split_sources_dest(args.paths);
    validate_sources(&sources)?;
    validate_dest(&sources, &dest)?;

    let mut operations = Vec::new();
    let mut total_bytes = 0u64;

    for src in &sources {
        let dst = resolve_destination(src, &dest, sources.len() > 1, opts)?;
        collect_operations(src, &dst, opts, &mut operations, &mut total_bytes)?;
    }

    let progress = ProgressBar::new(total_bytes);
    let template = if args.percent {
        "{bar:40.cyan/blue} {percent:>3}% {msg}"
    } else {
        "{bar:40.cyan/blue} {bytes}/{total_bytes} {msg}"
    };
    progress.set_style(
        ProgressStyle::with_template(template)
            .map_err(|e| e.to_string())?
            .progress_chars("=> "),
    );

    execute_operations(&operations, opts, &progress)?;

    if total_bytes > 0 {
        progress.finish_with_message("done");
    }
    Ok(())
}

fn split_sources_dest(mut paths: Vec<PathBuf>) -> (Vec<PathBuf>, PathBuf) {
    let dest = paths.pop().expect("clap enforces at least two paths");
    (paths, dest)
}

fn validate_sources(sources: &[PathBuf]) -> Result<(), String> {
    for src in sources {
        if !src.exists() {
            return Err(format!(
                "cannot stat '{}': No such file or directory",
                src.display()
            ));
        }
    }
    Ok(())
}

fn validate_dest(sources: &[PathBuf], dest: &Path) -> Result<(), String> {
    if sources.len() > 1 && !dest.is_dir() {
        return Err(format!(
            "target '{}' is not an existing directory",
            dest.display()
        ));
    }
    Ok(())
}

fn resolve_destination(
    src: &Path,
    dest: &Path,
    multi_source: bool,
    opts: Options,
) -> Result<PathBuf, String> {
    if opts.parents {
        if !dest.is_dir() {
            return Err(format!(
                "with --parents, destination '{}' must be an existing directory",
                dest.display()
            ));
        }
        return Ok(join_with_parents(dest, src));
    }

    if multi_source || dest.is_dir() {
        let name = src.file_name().ok_or_else(|| {
            format!(
                "invalid source path '{}': missing file name component",
                src.display()
            )
        })?;
        return Ok(dest.join(name));
    }
    Ok(dest.to_path_buf())
}

fn join_with_parents(dest: &Path, src: &Path) -> PathBuf {
    let relative: PathBuf = src
        .components()
        .filter(|component| !matches!(component, Component::RootDir))
        .collect();
    dest.join(relative)
}

fn collect_operations(
    src: &Path,
    dst: &Path,
    opts: Options,
    operations: &mut Vec<Operation>,
    total_bytes: &mut u64,
) -> Result<(), String> {
    let src_meta_link = fs::symlink_metadata(src).map_err(io_to_string(src))?;
    if src_meta_link.file_type().is_symlink() && opts.symlink_mode == SymlinkMode::NoDereference {
        operations.push(Operation::CopySymlink {
            src: src.to_path_buf(),
            dst: dst.to_path_buf(),
        });
        return Ok(());
    }

    let src_meta = fs::metadata(src).map_err(io_to_string(src))?;
    if src_meta.is_dir() {
        if !opts.recursive {
            return Err(format!("omitting directory '{}'; use -r", src.display()));
        }
        operations.push(Operation::CreateDir {
            dst: dst.to_path_buf(),
        });

        let entries = fs::read_dir(src).map_err(io_to_string(src))?;
        for entry in entries {
            let entry = entry.map_err(|e| e.to_string())?;
            let child_src = entry.path();
            let child_name = entry.file_name();
            let child_dst = dst.join(child_name);
            collect_operations(&child_src, &child_dst, opts, operations, total_bytes)?;
        }
        if opts.archive {
            operations.push(Operation::PreserveDirMetadata {
                src_meta,
                dst: dst.to_path_buf(),
            });
        }
        return Ok(());
    }

    if src_meta.is_file() {
        if same_file(src, dst)? {
            return Err(format!(
                "'{}' and '{}' are the same file",
                src.display(),
                dst.display()
            ));
        }
        *total_bytes += src_meta.len();
        operations.push(Operation::CopyFile {
            src: src.to_path_buf(),
            dst: dst.to_path_buf(),
            src_meta,
        });
        return Ok(());
    }

    Err(format!("unsupported file type '{}'", src.display()))
}

fn same_file(src: &Path, dst: &Path) -> Result<bool, String> {
    let src_meta = fs::metadata(src).map_err(io_to_string(src))?;
    let dst_meta = match fs::metadata(dst) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(err.to_string()),
    };
    Ok(src_meta.dev() == dst_meta.dev() && src_meta.ino() == dst_meta.ino())
}

fn execute_operations(
    operations: &[Operation],
    opts: Options,
    progress: &ProgressBar,
) -> Result<(), String> {
    for op in operations {
        match op {
            Operation::CreateDir { dst } => {
                if dst.exists() {
                    let dst_meta = fs::symlink_metadata(dst).map_err(io_to_string(dst))?;
                    if !dst_meta.is_dir() {
                        return Err(format!(
                            "cannot overwrite non-directory '{}' with directory",
                            dst.display()
                        ));
                    }
                } else {
                    fs::create_dir_all(dst).map_err(io_to_string(dst))?;
                }
            }
            Operation::PreserveDirMetadata { src_meta, dst } => {
                fs::set_permissions(dst, fs::Permissions::from_mode(src_meta.mode()))
                    .map_err(io_to_string(dst))?;
                preserve_timestamps(src_meta, dst)?;
            }
            Operation::CopyFile { src, dst, src_meta } => {
                if should_skip_existing(dst, opts)? {
                    if matches!(opts.overwrite_mode, OverwriteMode::NoClobber) {
                        shrink_progress_total(progress, src_meta.len());
                    }
                    continue;
                }
                progress.set_message(format!("copying {}", src.display()));
                copy_file_with_progress(src, dst, progress, opts.remove_destination)?;
                if opts.verbose {
                    println!("'{}' -> '{}'", src.display(), dst.display());
                }
                if opts.archive {
                    fs::set_permissions(dst, fs::Permissions::from_mode(src_meta.mode()))
                        .map_err(io_to_string(dst))?;
                    preserve_timestamps(src_meta, dst)?;
                }
            }
            Operation::CopySymlink { src, dst } => {
                if should_skip_existing(dst, opts)? {
                    continue;
                }
                progress.set_message(format!("link {}", src.display()));
                copy_symlink(src, dst)?;
                if opts.verbose {
                    println!("'{}' -> '{}'", src.display(), dst.display());
                }
            }
        }
    }
    Ok(())
}

fn copy_file_with_progress(
    src: &Path,
    dst: &Path,
    progress: &ProgressBar,
    remove_destination: bool,
) -> Result<(), String> {
    ensure_parent_dir(dst)?;
    prepare_destination_for_file(dst, remove_destination)?;

    let mut from = File::open(src).map_err(io_to_string(src))?;
    let mut to = File::create(dst).map_err(io_to_string(dst))?;
    let mut buffer = vec![0u8; 8 * 1024 * 1024];

    loop {
        let n = from.read(&mut buffer).map_err(io_to_string(src))?;
        if n == 0 {
            break;
        }
        to.write_all(&buffer[..n]).map_err(io_to_string(dst))?;
        progress.inc(n as u64);
    }
    Ok(())
}

fn copy_symlink(src: &Path, dst: &Path) -> Result<(), String> {
    ensure_parent_dir(dst)?;
    prepare_destination_for_symlink(dst)?;
    let target: OsString = fs::read_link(src)
        .map_err(io_to_string(src))?
        .into_os_string();
    symlink(&target, dst).map_err(io_to_string(dst))?;
    Ok(())
}

fn ensure_parent_dir(path: &Path) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(io_to_string(parent))?;
    }
    Ok(())
}

fn prepare_destination_for_file(path: &Path, remove_destination: bool) -> Result<(), String> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(io_to_string(path)(err)),
    };
    if meta.is_dir() {
        Err(format!(
            "cannot overwrite directory '{}' with non-directory",
            path.display()
        ))
    } else if remove_destination {
        fs::remove_file(path).map_err(io_to_string(path))
    } else {
        Ok(())
    }
}

fn prepare_destination_for_symlink(path: &Path) -> Result<(), String> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(io_to_string(path)(err)),
    };
    if meta.is_dir() {
        Err(format!(
            "cannot overwrite directory '{}' with non-directory",
            path.display()
        ))
    } else {
        fs::remove_file(path).map_err(io_to_string(path))
    }
}

fn preserve_timestamps(meta: &Metadata, dst: &Path) -> Result<(), String> {
    let atime = FileTime::from_last_access_time(meta);
    let mtime = FileTime::from_last_modification_time(meta);
    set_file_times(dst, atime, mtime).map_err(io_to_string(dst))
}

fn io_to_string(path: &Path) -> impl Fn(io::Error) -> String + '_ {
    move |err| format!("{}: {err}", path.display())
}

fn overwrite_mode_from_args(args: &Args) -> OverwriteMode {
    if args.no_clobber {
        OverwriteMode::NoClobber
    } else if args.interactive {
        OverwriteMode::Interactive
    } else if args.force {
        OverwriteMode::Default
    } else {
        OverwriteMode::Default
    }
}

fn symlink_mode_from_args(args: &Args) -> SymlinkMode {
    if args.dereference {
        SymlinkMode::Follow
    } else if args.no_dereference || args.no_dereference_links || args.archive {
        SymlinkMode::NoDereference
    } else {
        SymlinkMode::Follow
    }
}

fn should_skip_existing(path: &Path, opts: Options) -> Result<bool, String> {
    if !path_exists_or_is_symlink(path) {
        return Ok(false);
    }

    match opts.overwrite_mode {
        OverwriteMode::Default => Ok(false),
        OverwriteMode::NoClobber => Ok(true),
        OverwriteMode::Interactive => prompt_overwrite(path),
    }
}

fn prompt_overwrite(path: &Path) -> Result<bool, String> {
    eprint!("overwrite '{}'? [y/N] ", path.display());
    io::stderr().flush().map_err(|e| e.to_string())?;

    let mut input = String::new();
    io::stdin().read_line(&mut input).map_err(|e| e.to_string())?;
    let answer = input.trim().to_ascii_lowercase();
    Ok(!(answer == "y" || answer == "yes"))
}

fn shrink_progress_total(progress: &ProgressBar, skipped_bytes: u64) {
    if let Some(current) = progress.length() {
        progress.set_length(current.saturating_sub(skipped_bytes));
    }
}

fn path_exists_or_is_symlink(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok()
}
