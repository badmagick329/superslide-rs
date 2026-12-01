//! The notices Ctrl+C, Ctrl+Shift+C and Ctrl+V end with.

use crate::clipboard::domain::{CopyFailure, PasteFailure};

pub fn copied(file_name: &str, result: &Result<(), CopyFailure>) -> String {
    match result {
        Ok(()) => format!("Copied {file_name} to the clipboard"),
        Err(failure) => format!("Cannot copy {file_name}: {failure}"),
    }
}

/// The notice for files put on the clipboard as a file list: an animation copied on its own, or
/// the marked images.
pub fn copied_files(files: &Copied, result: &Result<(), CopyFailure>) -> String {
    let (subject, as_what) = match files {
        Copied::One { file_name } => (file_name, "a file"),
        Copied::Several { images } => (images, "files"),
    };
    match result {
        Ok(()) => format!("Copied {subject} to the clipboard as {as_what}"),
        Err(failure) => format!("Cannot copy {subject} to the clipboard: {failure}"),
    }
}

/// Ctrl+Shift+C's notice, naming the one image whose path went or counting several.
pub fn copied_paths(paths: &Copied, result: &Result<(), CopyFailure>) -> String {
    let subject = match paths {
        Copied::One { file_name } => format!("the path of {file_name}"),
        Copied::Several { images } => format!("the paths of {images}"),
    };
    match result {
        Ok(()) => format!("Copied {subject}"),
        Err(failure) => format!("Cannot copy {subject}: {failure}"),
    }
}

/// Whose files or paths a copy took. A Ctrl+Shift+C of one marked image is `One`, which reads
/// better than "the paths of 1 image"; a file copy is `One` only for the unmarked image on
/// screen, so a marked copy's notice reads the same whatever the count.
pub enum Copied<'a> {
    One {
        file_name: &'a str,
    },
    /// `images` is already worded, such as `3 images`.
    Several {
        images: &'a str,
    },
}

pub fn paste_failed(failure: &PasteFailure) -> String {
    match failure {
        PasteFailure::NoImage => "No image on the clipboard".to_owned(),
        PasteFailure::Busy => "Another app is using the clipboard; try again".to_owned(),
        PasteFailure::TooLarge => "The clipboard image is too large to open".to_owned(),
        PasteFailure::Failed(reason) => format!("Cannot read the clipboard: {reason}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_path_copy_names_one_image_and_counts_several() {
        let one = Copied::One { file_name: "a.jpg" };
        let three = Copied::Several { images: "3 images" };
        let busy = Err(CopyFailure::Clipboard("busy".to_owned()));
        assert_eq!(copied_paths(&one, &Ok(())), "Copied the path of a.jpg");
        assert_eq!(
            copied_paths(&three, &Ok(())),
            "Copied the paths of 3 images"
        );
        assert_eq!(
            copied_paths(&one, &busy),
            "Cannot copy the path of a.jpg: busy"
        );
        assert_eq!(
            copied_paths(&three, &busy),
            "Cannot copy the paths of 3 images: busy"
        );
    }

    #[test]
    fn a_file_copy_names_the_animation_and_counts_marked_images() {
        let one = Copied::One { file_name: "a.gif" };
        let marked = Copied::Several { images: "1 image" };
        let busy = Err(CopyFailure::Clipboard("busy".to_owned()));
        assert_eq!(
            copied_files(&one, &Ok(())),
            "Copied a.gif to the clipboard as a file"
        );
        assert_eq!(
            copied_files(&marked, &Ok(())),
            "Copied 1 image to the clipboard as files"
        );
        assert_eq!(
            copied_files(&one, &busy),
            "Cannot copy a.gif to the clipboard: busy"
        );
    }
}
