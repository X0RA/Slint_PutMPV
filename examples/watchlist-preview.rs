//! Standalone watchlist states without credentials or network requests.
slint::slint! {
    import { WatchlistPreview } from "../ui/previews/watchlist-preview.slint";
    export component Preview inherits WatchlistPreview { }
}
fn main() -> Result<(), slint::PlatformError> {
    use slint::ComponentHandle;
    Preview::new()?.run()
}
