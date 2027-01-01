fn main() {
    // Listing the commands makes each one need an explicit permission.
    tauri_build::try_build(tauri_build::Attributes::new().app_manifest(
        tauri_build::AppManifest::new().commands(&[
            "snapshot",
            "set_visible",
            "set_name",
            "set_active",
            "connect",
            "pair_answer",
            "disconnect",
            "forget",
            "block",
            "unblock",
            "pick_and_send",
            "answer_offer",
            "cancel_transfer",
            "clear_transfer",
            "transfer_files",
            "open_folder",
            "thumbnail",
            "platform",
            "shared_count",
            "send_shared",
            "ask_permissions",
        ]),
    ))
    .expect("tauri build failed");
}
