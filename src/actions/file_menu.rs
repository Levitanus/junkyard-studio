use std::{path::PathBuf, rc::Rc};

use gtk4::{Application, ApplicationWindow, FileChooserAction, FileChooserNative, gio, prelude::*};

pub type SessionAction = Rc<dyn Fn(PathBuf) -> Result<(), String>>;

pub fn menu() -> gio::Menu {
    let file_menu = gio::Menu::new();
    file_menu.append(Some("Save session…"), Some("app.save-session"));
    file_menu.append(Some("Load session…"), Some("app.load-session"));
    file_menu.append(Some("Exit"), Some("app.quit"));
    let menu = gio::Menu::new();
    menu.append_submenu(Some("File"), &file_menu);
    menu
}

pub fn install(
    app: &Application,
    window: &ApplicationWindow,
    save_session: SessionAction,
    load_session: SessionAction,
) {
    let save_action = gio::SimpleAction::new("save-session", None);
    save_action.connect_activate({
        let window = window.clone();
        move |_, _| {
            let chooser = FileChooserNative::new(
                Some("Save session"),
                Some(&window),
                FileChooserAction::Save,
                Some("Save"),
                Some("Cancel"),
            );
            chooser.set_current_name("session.vr-session");
            add_session_filter(&chooser);
            if let Some(folder) = crate::preferences::last_directory("session-save") {
                let folder = gio::File::for_path(folder);
                if let Err(error) = chooser.set_current_folder(Some(&folder)) {
                    log::warn!("Could not show saved session folder: {error}");
                }
            }
            chooser.connect_response({
                let window = window.clone();
                let save_session = save_session.clone();
                move |chooser, response| {
                    if response == gtk4::ResponseType::Accept {
                        if let Some(path) = chooser.file().and_then(|file| file.path()) {
                            let path = ensure_session_extension(path);
                            crate::preferences::remember_directory("session-save", path.clone());
                            if let Err(error) = save_session(path) {
                                show_error(&window, &error);
                            }
                        } else {
                            show_error(&window, "The selected session path is unavailable.");
                        }
                    }
                    chooser.destroy();
                }
            });
            chooser.show();
        }
    });
    app.add_action(&save_action);

    let load_action = gio::SimpleAction::new("load-session", None);
    load_action.connect_activate({
        let window = window.clone();
        move |_, _| {
            let chooser = FileChooserNative::new(
                Some("Load session"),
                Some(&window),
                FileChooserAction::Open,
                Some("Load"),
                Some("Cancel"),
            );
            chooser.connect_response({
                let window = window.clone();
                let load_session = load_session.clone();
                move |chooser, response| {
                    if response == gtk4::ResponseType::Accept {
                        if let Some(path) = chooser.file().and_then(|file| file.path()) {
                            crate::preferences::remember_directory("session-load", path.clone());
                            if let Err(error) = load_session(path) {
                                show_error(&window, &error);
                            }
                        } else {
                            show_error(&window, "The selected session path is unavailable.");
                        }
                    }
                    chooser.destroy();
                }
            });
            add_session_filter(&chooser);
            if let Some(folder) = crate::preferences::last_directory("session-load") {
                let folder = gio::File::for_path(folder);
                if let Err(error) = chooser.set_current_folder(Some(&folder)) {
                    log::warn!("Could not show saved session load folder: {error}");
                }
            }
            chooser.show();
        }
    });
    app.add_action(&load_action);

    let quit = gio::SimpleAction::new("quit", None);
    quit.connect_activate({
        let app = app.clone();
        move |_, _| app.quit()
    });
    app.add_action(&quit);
}

fn add_session_filter(chooser: &FileChooserNative) {
    let session_filter = gtk4::FileFilter::new();
    session_filter.set_name(Some("Junkyard Studio sessions (*.vr-session)"));
    session_filter.add_pattern("*.vr-session");
    chooser.add_filter(&session_filter);
    let all_files = gtk4::FileFilter::new();
    all_files.set_name(Some("All files"));
    all_files.add_pattern("*");
    chooser.add_filter(&all_files);
    chooser.set_filter(&session_filter);
}

fn ensure_session_extension(path: PathBuf) -> PathBuf {
    if path
        .extension()
        .is_some_and(|extension| extension == "vr-session")
    {
        path
    } else {
        path.with_extension("vr-session")
    }
}

#[cfg(test)]
mod tests {
    use super::ensure_session_extension;
    use std::path::PathBuf;

    #[test]
    fn session_save_path_gets_the_dedicated_extension() {
        assert_eq!(
            ensure_session_extension(PathBuf::from("/tmp/take.json")),
            PathBuf::from("/tmp/take.vr-session")
        );
        assert_eq!(
            ensure_session_extension(PathBuf::from("/tmp/take.vr-session")),
            PathBuf::from("/tmp/take.vr-session")
        );
    }
}

pub fn show_error(window: &ApplicationWindow, message: &str) {
    let dialog = gtk4::MessageDialog::builder()
        .transient_for(window)
        .modal(true)
        .message_type(gtk4::MessageType::Error)
        .buttons(gtk4::ButtonsType::Close)
        .text(message)
        .build();
    dialog.connect_response(|dialog, _| dialog.close());
    dialog.present();
}
