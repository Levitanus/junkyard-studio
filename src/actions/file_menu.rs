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
            chooser.set_current_name("session.json");
            chooser.connect_response({
                let window = window.clone();
                let save_session = save_session.clone();
                move |chooser, response| {
                    if response == gtk4::ResponseType::Accept {
                        if let Some(path) = chooser.file().and_then(|file| file.path()) {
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
