use clap::Parser;
use matsim_rust::simulation::events::utils::merge_event_folder;
use matsim_rust::simulation::id;
use matsim_rust::simulation::logging::init_std_out_logging_thread_local;
use std::path::PathBuf;

/// Merges the partitioned event files `events.<rank>.<format>` of a folder by time into a single
/// file, whose format follows its extension (xml, xml.gz, xml.zst or binpb).
#[derive(Parser, Debug)]
struct InputArgs {
    /// Folder with the event files `events.<rank>.<format>`
    #[arg(long)]
    folder: PathBuf,
    /// Merged events file; the extension selects the format
    #[arg(long)]
    output: PathBuf,
    /// Delete the event files of the ranks after merging (and the folder if it is empty then)
    #[arg(long)]
    delete_input: bool,
    /// Id store of the run (`output_ids.binpb`), needed to read protobuf events
    #[arg(long)]
    id_store: Option<PathBuf>,
}

fn main() {
    let _g = init_std_out_logging_thread_local();
    let args = InputArgs::parse();

    if let Some(id_store) = &args.id_store {
        id::load_from_file(id_store);
    }

    merge_event_folder(&args.folder, &args.output, args.delete_input)
        .unwrap_or_else(|error| panic!("Failed to merge events: {error}"));
}
