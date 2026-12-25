use gtk4::{Application, Label, gio, prelude::*};

pub fn menu() -> gio::Menu {
    let file_menu = gio::Menu::new();
    file_menu.append(Some("Save scene"), Some("app.save-scene"));
    file_menu.append(Some("Load scene"), Some("app.load-scene"));
    file_menu.append(Some("Exit"), Some("app.quit"));
    let menu = gio::Menu::new();
    menu.append_submenu(Some("File"), &file_menu);
    menu
}

pub fn install(app: &Application, overview: &Label) {
    let save_scene = gio::SimpleAction::new("save-scene", None);
    save_scene.connect_activate({
        let overview = overview.clone();
        move |_, _| {
            log::warn!("Save scene requested, but scene persistence is not implemented");
            overview.set_text("Scene saving is not implemented yet.");
        }
    });
    app.add_action(&save_scene);

    let load_scene = gio::SimpleAction::new("load-scene", None);
    load_scene.connect_activate({
        let overview = overview.clone();
        move |_, _| {
            log::warn!("Load scene requested, but scene persistence is not implemented");
            overview.set_text("Scene loading is not implemented yet.");
        }
    });
    app.add_action(&load_scene);

    let quit = gio::SimpleAction::new("quit", None);
    quit.connect_activate({
        let app = app.clone();
        move |_, _| app.quit()
    });
    app.add_action(&quit);
}
