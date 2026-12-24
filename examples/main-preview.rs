//! Standalone main app preview with mock data (no credentials or network requests).
slint::slint! {
    import { MainPreview } from "../ui/previews/main-preview.slint";
    export component Preview inherits MainPreview { }
}

fn main() -> Result<(), slint::PlatformError> {
    use slint::ComponentHandle;
    Preview::new()?.run()
}
