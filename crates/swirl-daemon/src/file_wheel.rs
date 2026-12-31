// The same selection, labels and paged chooser are used on both desktops.
struct FileWheel {
    menu: Arc<MenuSnapshot>,
    paths: Vec<PathBuf>,
    selection_label: Option<Arc<str>>,
    choices: Vec<Arc<Self>>,
}

impl FileWheel {
    fn for_selection(menus: FileMenus, config: &ValidatedConfig) -> Arc<Self> {
        match menus {
            FileMenus::Direct(menu) => Self::action_wheel(menu),
            FileMenus::Chooser { title, choices } => Self::chooser_page(
                config,
                &title,
                choices
                    .into_iter()
                    .map(|menu| {
                        let label = menu.label.clone();
                        (label, Self::action_wheel(menu))
                    })
                    .collect(),
            ),
        }
    }

    fn action_wheel(menu: FileMenu) -> Arc<Self> {
        let mut snapshot = (*menu.snapshot).clone();
        snapshot.label.clone_from(&menu.selection_label);
        Arc::new(Self {
            menu: Arc::new(snapshot),
            paths: menu.paths,
            selection_label: Some(Arc::from(menu.selection_label)),
            choices: Vec::new(),
        })
    }

    fn chooser_page(
        config: &ValidatedConfig,
        title: &str,
        mut choices: Vec<(String, Arc<Self>)>,
    ) -> Arc<Self> {
        if choices.len() > MAX_CHILDREN_PER_RING {
            let rest = choices.split_off(MAX_CHILDREN_PER_RING - 1);
            choices.push(("More menus".into(), Self::chooser_page(config, title, rest)));
        }
        let (items, choices) = choices
            .into_iter()
            .enumerate()
            .map(|(index, (label, wheel))| {
                (
                    MenuItem::branch(format!("file-choice-{index}"), label, Vec::new()),
                    wheel,
                )
            })
            .unzip();
        Self::temporary(config, title, items, choices)
    }

    fn temporary(
        config: &ValidatedConfig,
        title: &str,
        items: Vec<MenuItem>,
        choices: Vec<Arc<Self>>,
    ) -> Arc<Self> {
        let mut menu = Menu::new("file-chooser", items);
        menu.layout = ItemLayout::Equal;
        let mut theme = (*config.global_theme).clone();
        theme.labels = if choices.is_empty() {
            crate::theme::Labels::Center
        } else {
            crate::theme::Labels::Below
        };
        Arc::new(Self {
            menu: Arc::new(MenuSnapshot {
                menu,
                label: title.to_owned(),
                interaction: config.interaction(),
                behavior: MenuBehavior::default(),
                theme: Arc::new(theme),
            }),
            paths: Vec::new(),
            selection_label: None,
            choices,
        })
    }

    fn waiting(config: &ValidatedConfig) -> Arc<Self> {
        Self::temporary(
            config,
            "Waiting for files",
            vec![MenuItem::branch("waiting", "Waiting for files", Vec::new())],
            Vec::new(),
        )
    }
}
