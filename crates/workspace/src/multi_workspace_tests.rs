use std::path::PathBuf;

use super::*;
use crate::item::test::TestItem;
use agent_settings::AgentSettings;
use client::proto;
use fs::{FakeFs, Fs};
use gpui::{TestAppContext, VisualTestContext};
use project::DisableAiSettings;
use serde_json::json;
use settings::{Settings, SettingsStore};
use util::path;

fn init_test(cx: &mut TestAppContext) {
    cx.update(|cx| {
        let settings_store = SettingsStore::test(cx);
        cx.set_global(settings_store);
        // A database of its own: in the shared one, a test reading while
        // another writes can find its tables locked.
        cx.set_global(db::AppDatabase::test_new());
        theme_settings::init(theme::LoadThemes::JustBase, cx);
        DisableAiSettings::register(cx);
    });
}

fn setup_multi_workspace<'a>(
    projects: &[Entity<Project>],
    cx: &'a mut TestAppContext,
) -> (Entity<MultiWorkspace>, &'a mut VisualTestContext) {
    let mut iterator = projects.iter();
    let project = iterator
        .next()
        .expect("At least one project should be provided")
        .clone();

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));

    for project in iterator {
        multi_workspace.update_in(cx, |multi_workspace, window, cx| {
            multi_workspace.test_add_workspace(project.clone(), window, cx);
        })
    }

    // Opening the sidebar retains the workspaces and establishes their project groups.
    multi_workspace.update(cx, |multi_workspace, cx| multi_workspace.open_sidebar(cx));
    cx.run_until_parked();

    (multi_workspace, cx)
}

#[gpui::test]
async fn test_sidebar_disabled_when_disable_ai_is_enabled(cx: &mut TestAppContext) {
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    let project = Project::test(fs, [], cx).await;

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));

    multi_workspace.read_with(cx, |mw, cx| {
        assert!(mw.multi_workspace_enabled(cx));
    });

    multi_workspace.update_in(cx, |mw, _window, cx| {
        mw.open_sidebar(cx);
        assert!(mw.sidebar_open());
    });

    cx.update(|_window, cx| {
        DisableAiSettings::override_global(DisableAiSettings { disable_ai: true }, cx);
    });
    cx.run_until_parked();

    multi_workspace.read_with(cx, |mw, cx| {
        assert!(
            !mw.sidebar_open(),
            "Sidebar should be closed when disable_ai is true"
        );
        assert!(
            !mw.multi_workspace_enabled(cx),
            "Multi-workspace should be disabled when disable_ai is true"
        );
    });

    multi_workspace.update_in(cx, |mw, window, cx| {
        mw.toggle_sidebar(window, cx);
    });
    multi_workspace.read_with(cx, |mw, _cx| {
        assert!(
            !mw.sidebar_open(),
            "Sidebar should remain closed when toggled with disable_ai true"
        );
    });

    cx.update(|_window, cx| {
        DisableAiSettings::override_global(DisableAiSettings { disable_ai: false }, cx);
    });
    cx.run_until_parked();

    multi_workspace.read_with(cx, |mw, cx| {
        assert!(
            mw.multi_workspace_enabled(cx),
            "Multi-workspace should be enabled after re-enabling AI"
        );
        assert!(
            !mw.sidebar_open(),
            "Sidebar should still be closed after re-enabling AI (not auto-opened)"
        );
    });

    multi_workspace.update_in(cx, |mw, window, cx| {
        mw.toggle_sidebar(window, cx);
    });
    multi_workspace.read_with(cx, |mw, _cx| {
        assert!(
            mw.sidebar_open(),
            "Sidebar should open when toggled after re-enabling AI"
        );
    });
}

#[gpui::test]
async fn test_multi_workspace_collapses_when_agent_is_disabled(cx: &mut TestAppContext) {
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree("/root_a", json!({ "file.txt": "" })).await;
    fs.insert_tree("/root_b", json!({ "file.txt": "" })).await;
    let project_a = Project::test(fs.clone(), ["/root_a".as_ref()], cx).await;
    let project_b = Project::test(fs, ["/root_b".as_ref()], cx).await;

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project_a, window, cx));

    multi_workspace.update_in(cx, |multi_workspace, window, cx| {
        multi_workspace.test_add_workspace(project_b, window, cx);
    });
    cx.run_until_parked();

    multi_workspace.read_with(cx, |multi_workspace, cx| {
        assert!(multi_workspace.multi_workspace_enabled(cx));
        assert_eq!(multi_workspace.workspaces().count(), 2);
    });

    cx.update(|_window, cx| {
        let mut settings = AgentSettings::get_global(cx).clone();
        settings.enabled = false;
        AgentSettings::override_global(settings, cx);
    });
    cx.run_until_parked();

    multi_workspace.read_with(cx, |multi_workspace, cx| {
        assert!(!multi_workspace.multi_workspace_enabled(cx));
        assert!(!multi_workspace.sidebar_open());
        assert_eq!(multi_workspace.workspaces().count(), 1);
        assert!(multi_workspace.project_group_keys().is_empty());
    });
}

#[gpui::test]
async fn test_project_group_keys_initial(cx: &mut TestAppContext) {
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree("/root_a", json!({ "file.txt": "" })).await;
    let project = Project::test(fs, ["/root_a".as_ref()], cx).await;

    let expected_key = project.read_with(cx, |project, cx| project.project_group_key(cx));

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));

    multi_workspace.update(cx, |mw, cx| {
        mw.open_sidebar(cx);
    });

    multi_workspace.read_with(cx, |mw, _cx| {
        let keys: Vec<ProjectGroupKey> = mw.project_group_keys();
        assert_eq!(keys.len(), 1, "should have exactly one key on creation");
        assert_eq!(keys[0], expected_key);
    });
}

#[gpui::test]
async fn test_project_group_keys_add_workspace(cx: &mut TestAppContext) {
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree("/root_a", json!({ "file.txt": "" })).await;
    fs.insert_tree("/root_b", json!({ "file.txt": "" })).await;
    let project_a = Project::test(fs.clone(), ["/root_a".as_ref()], cx).await;
    let project_b = Project::test(fs.clone(), ["/root_b".as_ref()], cx).await;

    let key_a = project_a.read_with(cx, |p, cx| p.project_group_key(cx));
    let key_b = project_b.read_with(cx, |p, cx| p.project_group_key(cx));
    assert_ne!(
        key_a, key_b,
        "different roots should produce different keys"
    );

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project_a, window, cx));

    multi_workspace.update(cx, |mw, cx| {
        mw.open_sidebar(cx);
    });

    multi_workspace.read_with(cx, |mw, _cx| {
        assert_eq!(mw.project_group_keys().len(), 1);
    });

    // Adding a workspace with a different project root adds a new key.
    multi_workspace.update_in(cx, |mw, window, cx| {
        mw.test_add_workspace(project_b, window, cx);
    });

    multi_workspace.read_with(cx, |mw, _cx| {
        let keys: Vec<ProjectGroupKey> = mw.project_group_keys();
        assert_eq!(
            keys.len(),
            2,
            "should have two keys after adding a second workspace"
        );
        assert_eq!(keys[0], key_b);
        assert_eq!(keys[1], key_a);
    });
}

#[gpui::test]
async fn test_move_active_project_group_actions(cx: &mut TestAppContext) {
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree("/root_a", json!({ "file.txt": "" })).await;
    fs.insert_tree("/root_b", json!({ "file.txt": "" })).await;
    let project_a = Project::test(fs.clone(), ["/root_a".as_ref()], cx).await;
    let project_b = Project::test(fs, ["/root_b".as_ref()], cx).await;

    let key_a = project_a.read_with(cx, |project, cx| project.project_group_key(cx));
    let key_b = project_b.read_with(cx, |project, cx| project.project_group_key(cx));

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project_a, window, cx));
    multi_workspace.update_in(cx, |multi_workspace, window, cx| {
        multi_workspace.test_add_workspace(project_b, window, cx);
    });

    assert_eq!(
        multi_workspace.read_with(cx, |multi_workspace, _| {
            multi_workspace.project_group_keys()
        }),
        vec![key_b.clone(), key_a.clone()]
    );

    cx.dispatch_action(MoveProjectDown);
    assert_eq!(
        multi_workspace.read_with(cx, |multi_workspace, _| {
            multi_workspace.project_group_keys()
        }),
        vec![key_a.clone(), key_b.clone()]
    );

    cx.dispatch_action(MoveProjectDown);
    assert_eq!(
        multi_workspace.read_with(cx, |multi_workspace, _| {
            multi_workspace.project_group_keys()
        }),
        vec![key_a.clone(), key_b.clone()]
    );

    cx.dispatch_action(MoveProjectUp);
    assert_eq!(
        multi_workspace.read_with(cx, |multi_workspace, _| {
            multi_workspace.project_group_keys()
        }),
        vec![key_b, key_a]
    );
}

#[gpui::test]
async fn test_open_new_window_does_not_open_sidebar_on_existing_window(cx: &mut TestAppContext) {
    init_test(cx);

    let app_state = cx.update(AppState::test);
    let fs = app_state.fs.as_fake();
    fs.insert_tree(path!("/project_a"), json!({ "file.txt": "" }))
        .await;
    fs.insert_tree(path!("/project_b"), json!({ "file.txt": "" }))
        .await;

    let project = Project::test(app_state.fs.clone(), [path!("/project_a").as_ref()], cx).await;

    let window = cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));

    window
        .read_with(cx, |mw, _cx| {
            assert!(!mw.sidebar_open(), "sidebar should start closed",);
        })
        .unwrap();

    cx.update(|cx| {
        open_paths(
            &[PathBuf::from(path!("/project_b"))],
            app_state,
            OpenOptions {
                open_mode: OpenMode::NewWindow,
                ..OpenOptions::default()
            },
            cx,
        )
    })
    .await
    .unwrap();

    window
        .read_with(cx, |mw, _cx| {
            assert!(
                !mw.sidebar_open(),
                "opening a project in a new window must not open the sidebar on the original window",
            );
        })
        .unwrap();
}

#[gpui::test]
async fn test_open_directory_in_existing_window_opens_sidebar(cx: &mut TestAppContext) {
    init_test(cx);

    let app_state = cx.update(AppState::test);
    let fs = app_state.fs.as_fake();
    fs.insert_tree(path!("/project_a"), json!({ "file.txt": "" }))
        .await;
    fs.insert_tree(path!("/project_b"), json!({ "file.txt": "" }))
        .await;

    let project = Project::test(app_state.fs.clone(), [path!("/project_a").as_ref()], cx).await;
    let window = cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));
    cx.run_until_parked();

    cx.update(|cx| {
        open_paths(
            &[PathBuf::from(path!("/project_b"))],
            app_state,
            OpenOptions::default(),
            cx,
        )
    })
    .await
    .unwrap();

    window
        .read_with(cx, |mw, _cx| {
            assert!(
                mw.sidebar_open(),
                "adding a directory to an existing window opens the sidebar by default",
            );
            assert_eq!(mw.workspaces().count(), 2);
        })
        .unwrap();
}

#[gpui::test]
async fn test_open_directory_in_existing_window_respects_auto_open_setting(
    cx: &mut TestAppContext,
) {
    init_test(cx);

    let app_state = cx.update(AppState::test);
    let fs = app_state.fs.as_fake();
    fs.insert_tree(path!("/project_a"), json!({ "file.txt": "" }))
        .await;
    fs.insert_tree(path!("/project_b"), json!({ "file.txt": "" }))
        .await;

    cx.update(|cx| {
        let mut settings = AgentSettings::get_global(cx).clone();
        settings.threads_sidebar.auto_open = false;
        AgentSettings::override_global(settings, cx);
    });

    let project = Project::test(app_state.fs.clone(), [path!("/project_a").as_ref()], cx).await;
    let window = cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));
    cx.run_until_parked();

    cx.update(|cx| {
        open_paths(
            &[PathBuf::from(path!("/project_b"))],
            app_state,
            OpenOptions::default(),
            cx,
        )
    })
    .await
    .unwrap();

    window
        .read_with(cx, |mw, _cx| {
            assert!(
                !mw.sidebar_open(),
                "the sidebar must stay closed when `threads_sidebar.auto_open` is disabled",
            );
            assert_eq!(
                mw.workspaces().count(),
                2,
                "the directory is still added to the existing window, and the workspace it \
                 replaces is retained",
            );
        })
        .unwrap();
}

#[gpui::test]
async fn test_open_directory_in_empty_workspace_does_not_open_sidebar(cx: &mut TestAppContext) {
    init_test(cx);

    let app_state = cx.update(AppState::test);
    let fs = app_state.fs.as_fake();
    fs.insert_tree(path!("/project"), json!({ "file.txt": "" }))
        .await;

    let project = Project::test(app_state.fs.clone(), [], cx).await;
    let window = cx.add_window(|window, cx| {
        let mw = MultiWorkspace::test_new(project, window, cx);
        // Simulate a blank project that has an untitled editor tab,
        // so that workspace_windows_for_location finds this window.
        mw.workspace().update(cx, |workspace, cx| {
            workspace.active_pane().update(cx, |pane, cx| {
                let item = cx.new(|cx| item::test::TestItem::new(cx));
                pane.add_item(Box::new(item), false, false, None, window, cx);
            });
        });
        mw
    });

    window
        .read_with(cx, |mw, _cx| {
            assert!(!mw.sidebar_open(), "sidebar should start closed");
        })
        .unwrap();

    // Simulate what open_workspace_for_paths does for an empty workspace:
    // it downgrades OpenMode::NewWindow to Activate and sets requesting_window.
    cx.update(|cx| {
        open_paths(
            &[PathBuf::from(path!("/project"))],
            app_state,
            OpenOptions {
                requesting_window: Some(window),
                open_mode: OpenMode::Activate,
                ..OpenOptions::default()
            },
            cx,
        )
    })
    .await
    .unwrap();

    window
        .read_with(cx, |mw, _cx| {
            assert!(
                !mw.sidebar_open(),
                "opening a directory in a blank project via the file picker must not open the sidebar",
            );
        })
        .unwrap();
}

#[gpui::test]
async fn test_project_group_keys_duplicate_not_added(cx: &mut TestAppContext) {
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree("/root_a", json!({ "file.txt": "" })).await;
    let project_a = Project::test(fs.clone(), ["/root_a".as_ref()], cx).await;
    // A second project entity pointing at the same path produces the same key.
    let project_a2 = Project::test(fs.clone(), ["/root_a".as_ref()], cx).await;

    let key_a = project_a.read_with(cx, |p, cx| p.project_group_key(cx));
    let key_a2 = project_a2.read_with(cx, |p, cx| p.project_group_key(cx));
    assert_eq!(key_a, key_a2, "same root path should produce the same key");

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project_a, window, cx));

    multi_workspace.update(cx, |mw, cx| {
        mw.open_sidebar(cx);
    });

    multi_workspace.update_in(cx, |mw, window, cx| {
        mw.test_add_workspace(project_a2, window, cx);
    });

    multi_workspace.read_with(cx, |mw, _cx| {
        let keys: Vec<ProjectGroupKey> = mw.project_group_keys();
        assert_eq!(
            keys.len(),
            1,
            "duplicate key should not be added when a workspace with the same root is inserted"
        );
    });
}

#[gpui::test]
async fn test_the_newest_project_of_a_folder_is_found(cx: &mut TestAppContext) {
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree("/root_a", json!({ "file.txt": "" })).await;
    let project_a = Project::test(fs.clone(), ["/root_a".as_ref()], cx).await;
    // Another project of the folder, as one that took the place of the
    // first, which stays in the window for its unsaved changes.
    let project_a2 = Project::test(fs.clone(), ["/root_a".as_ref()], cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project_a, window, cx));
    multi_workspace.update(cx, |mw, cx| mw.open_sidebar(cx));
    let newer = multi_workspace.update_in(cx, |mw, window, cx| {
        mw.test_add_workspace(project_a2, window, cx)
    });
    multi_workspace.read_with(cx, |mw, cx| {
        assert_eq!(mw.workspaces().count(), 2);
        let found = mw.workspace_for_paths(&PathList::new(&["/root_a"]), None, cx);
        assert_eq!(found.map(|found| found.entity_id()), Some(newer.entity_id()));
    });
}

#[gpui::test]
async fn test_adding_worktree_updates_project_group_key(cx: &mut TestAppContext) {
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree("/root_a", json!({ "file.txt": "" })).await;
    fs.insert_tree("/root_b", json!({ "other.txt": "" })).await;
    let project = Project::test(fs.clone(), ["/root_a".as_ref()], cx).await;

    let initial_key = project.read_with(cx, |p, cx| p.project_group_key(cx));

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));

    // Open sidebar to retain the workspace and create the initial group.
    multi_workspace.update(cx, |mw, cx| {
        mw.open_sidebar(cx);
    });
    cx.run_until_parked();

    multi_workspace.read_with(cx, |mw, _cx| {
        let keys = mw.project_group_keys();
        assert_eq!(keys.len(), 1);
        assert_eq!(keys[0], initial_key);
    });

    // Add a second worktree to the project. This triggers WorktreeAdded →
    // handle_workspace_key_change, which should update the group key.
    project
        .update(cx, |project, cx| {
            project.find_or_create_worktree("/root_b", true, cx)
        })
        .await
        .expect("adding worktree should succeed");
    cx.run_until_parked();

    let updated_key = project.read_with(cx, |p, cx| p.project_group_key(cx));
    assert_ne!(
        initial_key, updated_key,
        "adding a worktree should change the project group key"
    );

    multi_workspace.read_with(cx, |mw, _cx| {
        let keys = mw.project_group_keys();
        assert!(
            keys.contains(&updated_key),
            "should contain the updated key; got {keys:?}"
        );
    });
}

#[gpui::test]
async fn test_find_or_create_local_workspace_reuses_active_workspace_when_sidebar_closed(
    cx: &mut TestAppContext,
) {
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree("/root_a", json!({ "file.txt": "" })).await;
    let project = Project::test(fs, ["/root_a".as_ref()], cx).await;

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));

    let active_workspace = multi_workspace.read_with(cx, |mw, cx| {
        assert!(
            mw.project_groups(cx).is_empty(),
            "sidebar-closed setup should start with no retained project groups"
        );
        mw.workspace().clone()
    });
    let active_workspace_id = active_workspace.entity_id();

    let workspace = multi_workspace
        .update_in(cx, |mw, window, cx| {
            mw.find_or_create_local_workspace(
                PathList::new(&[PathBuf::from("/root_a")]),
                None,
                None,
                OpenMode::Activate,
                None,
                window,
                cx,
            )
        })
        .await
        .expect("reopening the same local workspace should succeed");

    assert_eq!(
        workspace.entity_id(),
        active_workspace_id,
        "should reuse the current active workspace when the sidebar is closed"
    );

    multi_workspace.read_with(cx, |mw, _cx| {
        assert_eq!(
            mw.workspace().entity_id(),
            active_workspace_id,
            "active workspace should remain unchanged after reopening the same path"
        );
        assert_eq!(
            mw.workspaces().count(),
            1,
            "reusing the active workspace should not create a second open workspace"
        );
    });
}

#[gpui::test]
async fn test_find_or_create_workspace_uses_project_group_key_when_paths_are_missing(
    cx: &mut TestAppContext,
) {
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        "/project",
        json!({
            ".git": {},
            "src": {},
        }),
    )
    .await;
    cx.update(|cx| <dyn Fs>::set_global(fs.clone(), cx));
    let project = Project::test(fs.clone(), ["/project".as_ref()], cx).await;
    project
        .update(cx, |project, cx| project.git_scans_complete(cx))
        .await;

    let project_group_key = project.read_with(cx, |project, cx| project.project_group_key(cx));

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));

    let main_workspace = multi_workspace.read_with(cx, |mw, _cx| mw.workspace().clone());
    let main_workspace_id = main_workspace.entity_id();

    let workspace = multi_workspace
        .update_in(cx, |mw, window, cx| {
            mw.find_or_create_workspace(
                PathList::new(&[PathBuf::from("/wt-feature-a")]),
                None,
                Some(project_group_key.clone()),
                |_options, _window, _cx| Task::ready(Ok(None)),
                None,
                OpenMode::Activate,
                None,
                window,
                cx,
            )
        })
        .await
        .expect("opening a missing linked-worktree path should fall back to the project group key workspace");

    assert_eq!(
        workspace.entity_id(),
        main_workspace_id,
        "missing linked-worktree paths should reuse the main worktree workspace from the project group key"
    );

    multi_workspace.read_with(cx, |mw, cx| {
        assert_eq!(
            mw.workspace().entity_id(),
            main_workspace_id,
            "the active workspace should remain the main worktree workspace"
        );
        assert_eq!(
            PathList::new(&mw.workspace().read(cx).root_paths(cx)),
            project_group_key.path_list().clone(),
            "the activated workspace should use the project group key path list rather than the missing linked-worktree path"
        );
        assert_eq!(
            mw.workspaces().count(),
            1,
            "falling back to the project group key should not create a second workspace"
        );
    });
}

#[gpui::test]
async fn test_remove_fallback_via_find_or_create_skips_removed_workspaces(cx: &mut TestAppContext) {
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree("/root_a", json!({ "file.txt": "" })).await;
    let project_a = Project::test(fs.clone(), ["/root_a".as_ref()], cx).await;
    let project_b = Project::test(fs, ["/root_a".as_ref()], cx).await;

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project_a, window, cx));

    let workspace_a = multi_workspace.read_with(cx, |mw, _cx| mw.workspace().clone());
    let workspace_b = multi_workspace.update_in(cx, |mw, window, cx| {
        mw.test_add_workspace(project_b, window, cx)
    });
    cx.run_until_parked();

    multi_workspace.update_in(cx, |mw, window, cx| {
        mw.activate(workspace_a.clone(), None, window, cx);
    });

    let removed = multi_workspace
        .update_in(cx, |mw, window, cx| {
            mw.remove(
                vec![workspace_a.clone()],
                RemovalIntent::CloseProject,
                window,
                cx,
            )
        })
        .await
        .expect("removing the active workspace should succeed");
    assert!(removed, "the workspace should have been removed");

    multi_workspace.read_with(cx, |mw, _cx| {
        assert_eq!(
            mw.workspace().entity_id(),
            workspace_b.entity_id(),
            "the non-excluded workspace should become active"
        );
        assert!(
            mw.workspaces()
                .all(|workspace| workspace.entity_id() != workspace_a.entity_id()),
            "the removed workspace should be gone"
        );
    });
}

#[gpui::test]
async fn test_remove_keeping_the_project_does_not_switch_projects(cx: &mut TestAppContext) {
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree("/root_a", json!({ "file.txt": "" })).await;
    fs.insert_tree("/root_b", json!({ "file.txt": "" })).await;
    cx.update(|cx| <dyn Fs>::set_global(fs.clone(), cx));
    let project_a = Project::test(fs.clone(), ["/root_a".as_ref()], cx).await;
    let project_b = Project::test(fs, ["/root_b".as_ref()], cx).await;

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project_a, window, cx));

    let workspace_a = multi_workspace.read_with(cx, |mw, _cx| mw.workspace().clone());
    let _workspace_b = multi_workspace.update_in(cx, |mw, window, cx| {
        mw.test_add_workspace(project_b, window, cx)
    });
    cx.run_until_parked();

    multi_workspace.update_in(cx, |mw, window, cx| {
        mw.activate(workspace_a.clone(), None, window, cx);
    });
    cx.run_until_parked();

    multi_workspace
        .update_in(cx, |mw, window, cx| {
            mw.remove(
                vec![workspace_a.clone()],
                RemovalIntent::KeepProject,
                window,
                cx,
            )
        })
        .await
        .expect("removing the active workspace should succeed");
    cx.run_until_parked();

    multi_workspace.read_with(cx, |mw, cx| {
        assert_eq!(
            PathList::new(&mw.workspace().read(cx).root_paths(cx)),
            PathList::new(&[PathBuf::from("/root_a")]),
            "the replacement workspace should be in the removed workspace's project"
        );
    });
}

#[gpui::test]
async fn test_find_or_create_local_workspace_reuses_active_workspace_after_sidebar_open(
    cx: &mut TestAppContext,
) {
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree("/root_a", json!({ "file.txt": "" })).await;
    let project = Project::test(fs, ["/root_a".as_ref()], cx).await;

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));

    multi_workspace.update(cx, |mw, cx| {
        mw.open_sidebar(cx);
    });
    cx.run_until_parked();

    let active_workspace = multi_workspace.read_with(cx, |mw, cx| {
        assert_eq!(
            mw.project_groups(cx).len(),
            1,
            "opening the sidebar should retain the active workspace in a project group"
        );
        mw.workspace().clone()
    });
    let active_workspace_id = active_workspace.entity_id();

    let workspace = multi_workspace
        .update_in(cx, |mw, window, cx| {
            mw.find_or_create_local_workspace(
                PathList::new(&[PathBuf::from("/root_a")]),
                None,
                None,
                OpenMode::Activate,
                None,
                window,
                cx,
            )
        })
        .await
        .expect("reopening the same retained local workspace should succeed");

    assert_eq!(
        workspace.entity_id(),
        active_workspace_id,
        "should reuse the retained active workspace after the sidebar is opened"
    );

    multi_workspace.read_with(cx, |mw, _cx| {
        assert_eq!(
            mw.workspaces().count(),
            1,
            "reopening the same retained workspace should not create another workspace"
        );
    });
}

#[gpui::test]
async fn test_close_workspace_prefers_already_loaded_neighboring_workspace(
    cx: &mut TestAppContext,
) {
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree("/root_a", json!({ "file_a.txt": "" })).await;
    fs.insert_tree("/root_b", json!({ "file_b.txt": "" })).await;
    fs.insert_tree("/root_c", json!({ "file_c.txt": "" })).await;
    let project_a = Project::test(fs.clone(), ["/root_a".as_ref()], cx).await;
    let project_b = Project::test(fs.clone(), ["/root_b".as_ref()], cx).await;
    let project_b_key = project_b.read_with(cx, |project, cx| project.project_group_key(cx));
    let project_c = Project::test(fs, ["/root_c".as_ref()], cx).await;
    let project_c_key = project_c.read_with(cx, |project, cx| project.project_group_key(cx));

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project_a, window, cx));

    multi_workspace.update(cx, |multi_workspace, cx| {
        multi_workspace.open_sidebar(cx);
    });
    cx.run_until_parked();

    let workspace_a = multi_workspace.read_with(cx, |multi_workspace, _cx| {
        multi_workspace.workspace().clone()
    });
    let workspace_b = multi_workspace.update_in(cx, |multi_workspace, window, cx| {
        multi_workspace.test_add_workspace(project_b, window, cx)
    });

    multi_workspace.update_in(cx, |multi_workspace, window, cx| {
        multi_workspace.activate(workspace_a.clone(), None, window, cx);
        multi_workspace.test_add_project_group(ProjectGroup {
            key: project_c_key.clone(),
            workspaces: Vec::new(),
            expanded: true,
        });
    });

    multi_workspace.read_with(cx, |multi_workspace, _cx| {
        let keys = multi_workspace.project_group_keys();
        assert_eq!(
            keys.len(),
            3,
            "expected three project groups in the test setup"
        );
        assert_eq!(keys[0], project_b_key);
        assert_eq!(
            keys[1],
            workspace_a.read_with(cx, |workspace, cx| { workspace.project_group_key(cx) })
        );
        assert_eq!(keys[2], project_c_key);
        assert_eq!(
            multi_workspace.workspace().entity_id(),
            workspace_a.entity_id(),
            "workspace A should be active before closing"
        );
    });

    let closed = multi_workspace
        .update_in(cx, |multi_workspace, window, cx| {
            multi_workspace.remove(
                [workspace_a.clone()],
                RemovalIntent::CloseProject,
                window,
                cx,
            )
        })
        .await
        .expect("closing the active workspace should succeed");

    assert!(
        closed,
        "close_workspace should report that it removed a workspace"
    );

    multi_workspace.read_with(cx, |multi_workspace, cx| {
        assert_eq!(
            multi_workspace.workspace().entity_id(),
            workspace_b.entity_id(),
            "closing workspace A should activate the already-loaded workspace B instead of opening group C"
        );
        assert_eq!(
            multi_workspace.workspaces().count(),
            1,
            "only workspace B should remain loaded after closing workspace A"
        );
        assert!(
            multi_workspace
                .workspaces_for_project_group(&project_c_key, cx)
                .is_empty(),
            "the unloaded neighboring group C should remain unopened"
        );
    });
}

#[gpui::test]
async fn test_close_workspace_prefers_workspace_in_same_project_group(cx: &mut TestAppContext) {
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree("/project-a", json!({})).await;
    fs.insert_tree("/project-b", json!({})).await;

    let project_a_1 = Project::test(fs.clone(), ["/project-a".as_ref()], cx).await;
    let project_a_2 = Project::test(fs.clone(), ["/project-a".as_ref()], cx).await;
    let project_b = Project::test(fs, ["/project-b".as_ref()], cx).await;
    let key_a = project_a_1.read_with(cx, |project, cx| project.project_group_key(cx));
    let (multi_workspace, cx) = setup_multi_workspace(&[project_a_1, project_a_2, project_b], cx);

    let (workspace_a_1, workspace_a_2) = multi_workspace.read_with(cx, |multi_workspace, cx| {
        let mut workspaces = multi_workspace
            .workspaces_for_project_group(&key_a, cx)
            .into_iter();
        let first = workspaces
            .next()
            .expect("project group A should have a first workspace");
        let second = workspaces
            .next()
            .expect("project group A should have a second workspace");

        assert!(
            workspaces.next().is_none(),
            "project group A should have exactly two workspaces"
        );

        (first, second)
    });

    multi_workspace.update_in(cx, |multi_workspace, window, cx| {
        multi_workspace.activate(workspace_a_1.clone(), None, window, cx);
    });

    let closed = multi_workspace
        .update_in(cx, |multi_workspace, window, cx| {
            multi_workspace.remove(
                [workspace_a_1.clone()],
                RemovalIntent::CloseProject,
                window,
                cx,
            )
        })
        .await
        .expect("closing the active workspace should succeed");

    assert!(closed, "close_workspace should remove the active workspace");
    multi_workspace.read_with(cx, |multi_workspace, cx| {
        assert_eq!(
            multi_workspace.workspace(),
            &workspace_a_2,
            "the second workspace for project group a should be preferred"
        );

        assert_eq!(
            multi_workspace.workspaces_for_project_group(&key_a, cx),
            vec![workspace_a_2],
            "only the fallback workspace should remain in project group A"
        );
    });
}

#[gpui::test]
async fn test_close_workspace_opens_unloaded_local_neighbor(cx: &mut TestAppContext) {
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree("/project-a", json!({})).await;
    fs.insert_tree("/project-b", json!({})).await;
    cx.update(|cx| <dyn Fs>::set_global(fs.clone(), cx));

    let project_a = Project::test(fs.clone(), ["/project-a".as_ref()], cx).await;
    let project_b = Project::test(fs, ["/project-b".as_ref()], cx).await;
    let key_b = project_b.read_with(cx, |project, cx| project.project_group_key(cx));
    let (multi_workspace, cx) = setup_multi_workspace(&[project_a], cx);
    let workspace_a = multi_workspace.read_with(cx, |multi_workspace, _cx| {
        multi_workspace.workspace().clone()
    });

    multi_workspace.update(cx, |multi_workspace, _cx| {
        multi_workspace.test_add_project_group(ProjectGroup {
            key: key_b.clone(),
            workspaces: Vec::new(),
            expanded: true,
        });
    });

    let closed = multi_workspace
        .update_in(cx, |multi_workspace, window, cx| {
            multi_workspace.remove(
                [workspace_a.clone()],
                RemovalIntent::CloseProject,
                window,
                cx,
            )
        })
        .await
        .expect("closing the active workspace should succeed");

    assert!(closed, "close_workspace should remove the active workspace");
    multi_workspace.read_with(cx, |multi_workspace, cx| {
        assert_eq!(
            multi_workspace.workspace().read(cx).project_group_key(cx),
            key_b,
            "the unloaded local neighboring group should be opened"
        );
    });
}

#[gpui::test]
async fn test_remove_project_group_opens_unloaded_local_neighbor(cx: &mut TestAppContext) {
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree("/project-a", json!({})).await;
    fs.insert_tree("/project-b", json!({})).await;
    cx.update(|cx| <dyn Fs>::set_global(fs.clone(), cx));

    let project_a = Project::test(fs.clone(), ["/project-a".as_ref()], cx).await;
    let project_b = Project::test(fs, ["/project-b".as_ref()], cx).await;
    let key_a = project_a.read_with(cx, |project, cx| project.project_group_key(cx));
    let key_b = project_b.read_with(cx, |project, cx| project.project_group_key(cx));
    let (multi_workspace, cx) = setup_multi_workspace(&[project_a], cx);

    multi_workspace.update(cx, |multi_workspace, _cx| {
        multi_workspace.test_add_project_group(ProjectGroup {
            key: key_b.clone(),
            workspaces: Vec::new(),
            expanded: true,
        });
    });

    let removed = multi_workspace
        .update_in(cx, |multi_workspace, window, cx| {
            multi_workspace.remove_project_group(&key_a, window, cx)
        })
        .await
        .expect("removing the active project group should succeed");

    assert!(
        removed,
        "remove_project_group should remove the active group"
    );

    multi_workspace.read_with(cx, |multi_workspace, cx| {
        assert_eq!(
            multi_workspace.workspace().read(cx).project_group_key(cx),
            key_b,
            "the unloaded local neighboring group should be opened"
        );
    });
}

#[gpui::test]
async fn test_remove_project_group_replaces_unretained_active_workspace(cx: &mut TestAppContext) {
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree("/project-a", json!({})).await;

    let project_a = Project::test(fs, ["/project-a".as_ref()], cx).await;
    let key_a = project_a.read_with(cx, |project, cx| project.project_group_key(cx));
    let remote_key = ProjectGroupKey::new(
        Some(RemoteConnectionOptions::Mock(
            remote::MockConnectionOptions { id: 1 },
        )),
        PathList::new(&[PathBuf::from("/remote/project")]),
    );
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project_a, window, cx));
    let workspace_a = multi_workspace.read_with(cx, |multi_workspace, _cx| {
        multi_workspace.workspace().clone()
    });

    multi_workspace.update(cx, |multi_workspace, cx| {
        multi_workspace.restore_project_groups(
            vec![
                SerializedProjectGroupState {
                    key: key_a.clone(),
                    expanded: true,
                },
                SerializedProjectGroupState {
                    key: remote_key.clone(),
                    expanded: true,
                },
            ],
            cx,
        );

        assert!(
            !multi_workspace.active_workspace_is_retained(),
            "the active workspace should remain provisional"
        );
        assert_eq!(
            multi_workspace.project_group_keys(),
            vec![key_a.clone(), remote_key.clone()],
            "the remote project group should immediately follow the active local group"
        );
    });

    multi_workspace
        .update_in(cx, |multi_workspace, window, cx| {
            multi_workspace.remove_project_group(&key_a, window, cx)
        })
        .await
        .expect("removing the active project group should succeed");

    multi_workspace.read_with(cx, |multi_workspace, cx| {
        assert_ne!(
            multi_workspace.workspace(),
            &workspace_a,
            "removing the active project group should replace its provisional workspace"
        );
        assert!(
            multi_workspace
                .workspace()
                .read(cx)
                .root_paths(cx)
                .is_empty(),
            "an unloaded remote neighbor should fall back to an empty workspace"
        );
        assert_eq!(
            multi_workspace.project_group_keys(),
            vec![remote_key],
            "only the remote project group should remain"
        );
    });
}

#[gpui::test]
async fn test_switching_projects_with_sidebar_closed_retains_old_active_workspace(
    cx: &mut TestAppContext,
) {
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree("/root_a", json!({ "file_a.txt": "" })).await;
    fs.insert_tree("/root_b", json!({ "file_b.txt": "" })).await;
    let project_a = Project::test(fs.clone(), ["/root_a".as_ref()], cx).await;
    let project_b = Project::test(fs, ["/root_b".as_ref()], cx).await;

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project_a, window, cx));

    let workspace_a = multi_workspace.read_with(cx, |mw, cx| {
        assert!(
            mw.project_groups(cx).is_empty(),
            "sidebar-closed setup should start with no retained project groups"
        );
        mw.workspace().clone()
    });
    assert!(
        workspace_a.read_with(cx, |workspace, _cx| workspace.session_id().is_some()),
        "initial active workspace should start attached to the session"
    );

    let workspace_b = multi_workspace.update_in(cx, |mw, window, cx| {
        mw.test_add_workspace(project_b, window, cx)
    });
    cx.run_until_parked();

    multi_workspace.read_with(cx, |mw, cx| {
        assert_eq!(
            mw.workspace().entity_id(),
            workspace_b.entity_id(),
            "the new workspace should become active"
        );
        assert_eq!(
            mw.workspaces().count(),
            2,
            "the previous active workspace should remain open after switching with the sidebar closed"
        );
        assert_eq!(mw.project_groups(cx).len(), 2);
    });

    assert!(
        workspace_a.read_with(cx, |workspace, _cx| workspace.session_id().is_some()),
        "the previous active workspace should remain attached when switching away with the sidebar closed"
    );
}

#[gpui::test]
async fn test_remote_project_root_dir_changes_update_groups(cx: &mut TestAppContext) {
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree("/root_a", json!({ "file.txt": "" })).await;
    fs.insert_tree("/local_b", json!({ "file.txt": "" })).await;
    let project_a = Project::test(fs.clone(), ["/root_a".as_ref()], cx).await;
    let project_b = Project::test(fs.clone(), ["/local_b".as_ref()], cx).await;

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project_a, window, cx));

    multi_workspace.update(cx, |mw, cx| {
        mw.open_sidebar(cx);
    });
    cx.run_until_parked();

    let workspace_b = multi_workspace.update_in(cx, |mw, window, cx| {
        let workspace = cx.new(|cx| Workspace::test_new(project_b.clone(), window, cx));
        let key = workspace.read(cx).project_group_key(cx);
        mw.activate_provisional_workspace(workspace.clone(), key, window, cx);
        workspace
    });
    cx.run_until_parked();

    multi_workspace.read_with(cx, |mw, _cx| {
        assert_eq!(
            mw.workspace().entity_id(),
            workspace_b.entity_id(),
            "registered workspace should become active"
        );
    });

    let initial_key = project_b.read_with(cx, |p, cx| p.project_group_key(cx));
    multi_workspace.read_with(cx, |mw, _cx| {
        let keys = mw.project_group_keys();
        assert!(
            keys.contains(&initial_key),
            "project groups should contain the initial key for the registered workspace"
        );
    });

    let remote_worktree = project_b.update(cx, |project, cx| {
        project.add_test_remote_worktree("/remote/project", cx)
    });
    cx.run_until_parked();

    let worktree_id = remote_worktree.read_with(cx, |wt, _| wt.id().to_proto());
    remote_worktree.update(cx, |worktree, _cx| {
        worktree
            .as_remote()
            .unwrap()
            .update_from_remote(proto::UpdateWorktree {
                project_id: 0,
                worktree_id,
                abs_path: "/remote/project".to_string(),
                root_name: "project".to_string(),
                updated_entries: vec![proto::Entry {
                    id: 1,
                    is_dir: true,
                    path: "".to_string(),
                    inode: 1,
                    mtime: Some(proto::Timestamp {
                        seconds: 0,
                        nanos: 0,
                    }),
                    is_ignored: false,
                    is_hidden: false,
                    is_external: false,
                    is_fifo: false,
                    size: None,
                    canonical_path: None,
                    is_unloaded: false,
                }],
                removed_entries: vec![],
                scan_id: 1,
                is_last_update: true,
                updated_repositories: vec![],
                removed_repositories: vec![],
                root_repo_common_dir: None,
                root_repo_is_linked_worktree: false,
            });
    });
    cx.run_until_parked();

    let updated_key = project_b.read_with(cx, |p, cx| p.project_group_key(cx));
    assert_ne!(
        initial_key, updated_key,
        "remote worktree update should change the project group key"
    );

    multi_workspace.read_with(cx, |mw, _cx| {
        let keys = mw.project_group_keys();
        assert!(
            keys.contains(&updated_key),
            "project groups should contain the updated key after remote change; got {keys:?}"
        );
        assert!(
            !keys.contains(&initial_key),
            "project groups should no longer contain the stale initial key; got {keys:?}"
        );
    });
}

#[gpui::test]
async fn test_open_project_closes_empty_workspace_but_not_non_empty_ones(cx: &mut TestAppContext) {
    init_test(cx);
    let app_state = cx.update(AppState::test);
    let fs = app_state.fs.as_fake();
    fs.insert_tree(path!("/project_a"), json!({ "file_a.txt": "" }))
        .await;
    fs.insert_tree(path!("/project_b"), json!({ "file_b.txt": "" }))
        .await;

    // Start with an empty (no-worktrees) workspace.
    let project = Project::test(app_state.fs.clone(), [], cx).await;
    let window = cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));
    cx.run_until_parked();

    window
        .update(cx, |mw, _window, cx| mw.open_sidebar(cx))
        .unwrap();
    cx.run_until_parked();

    let empty_workspace = window
        .read_with(cx, |mw, _| mw.workspace().clone())
        .unwrap();
    let cx = &mut VisualTestContext::from_window(window.into(), cx);

    // Add a dirty untitled item to the empty workspace.
    let dirty_item = cx.new(|cx| TestItem::new(cx).with_dirty(true));
    empty_workspace.update_in(cx, |workspace, window, cx| {
        workspace.add_item_to_active_pane(Box::new(dirty_item.clone()), None, true, window, cx);
    });

    // Opening a project while the lone empty workspace has unsaved
    // changes prompts the user.
    let open_task = window
        .update(cx, |mw, window, cx| {
            mw.open_project(
                vec![PathBuf::from(path!("/project_a"))],
                OpenMode::Activate,
                window,
                cx,
            )
        })
        .unwrap();
    cx.run_until_parked();

    // Cancelling keeps the empty workspace.
    assert!(cx.has_pending_prompt(),);
    cx.simulate_prompt_answer("Cancel");
    cx.run_until_parked();
    assert_eq!(open_task.await.unwrap(), empty_workspace);
    window
        .read_with(cx, |mw, _cx| {
            assert_eq!(mw.workspaces().count(), 1);
            assert_eq!(mw.workspace(), &empty_workspace);
            assert_eq!(mw.project_group_keys(), vec![]);
        })
        .unwrap();

    // Discarding the unsaved changes closes the empty workspace
    // and opens the new project in its place.
    let open_task = window
        .update(cx, |mw, window, cx| {
            mw.open_project(
                vec![PathBuf::from(path!("/project_a"))],
                OpenMode::Activate,
                window,
                cx,
            )
        })
        .unwrap();
    cx.run_until_parked();

    assert!(cx.has_pending_prompt(),);
    cx.simulate_prompt_answer("Don't Save");
    cx.run_until_parked();

    let workspace_a = open_task.await.unwrap();
    assert_ne!(workspace_a, empty_workspace);

    window
        .read_with(cx, |mw, _cx| {
            assert_eq!(mw.workspaces().count(), 1);
            assert_eq!(mw.workspace(), &workspace_a);
            assert_eq!(
                mw.project_group_keys(),
                vec![ProjectGroupKey::new(
                    None,
                    PathList::new(&[path!("/project_a")])
                )]
            );
        })
        .unwrap();
    assert!(
        empty_workspace.read_with(cx, |workspace, _cx| workspace.session_id().is_none()),
        "the detached empty workspace should no longer be attached to the session",
    );

    let dirty_item = cx.new(|cx| TestItem::new(cx).with_dirty(true));
    workspace_a.update_in(cx, |workspace, window, cx| {
        workspace.add_item_to_active_pane(Box::new(dirty_item.clone()), None, true, window, cx);
    });

    // Opening another project does not close the existing project or prompt.
    let workspace_b = window
        .update(cx, |mw, window, cx| {
            mw.open_project(
                vec![PathBuf::from(path!("/project_b"))],
                OpenMode::Activate,
                window,
                cx,
            )
        })
        .unwrap()
        .await
        .unwrap();
    cx.run_until_parked();

    assert!(!cx.has_pending_prompt());
    assert_ne!(workspace_b, workspace_a);
    window
        .read_with(cx, |mw, _cx| {
            assert_eq!(mw.workspaces().count(), 2);
            assert_eq!(mw.workspace(), &workspace_b);
            assert_eq!(
                mw.project_group_keys(),
                vec![
                    ProjectGroupKey::new(None, PathList::new(&[path!("/project_b")])),
                    ProjectGroupKey::new(None, PathList::new(&[path!("/project_a")]))
                ]
            );
        })
        .unwrap();
    assert!(workspace_a.read_with(cx, |workspace, _cx| workspace.session_id().is_some()),);
}

#[gpui::test]
async fn test_close_workspace_with_remote_neighbor_does_not_create_local_workspace(
    cx: &mut TestAppContext,
) {
    // Regression test: closing a workspace whose neighboring group is
    // remote with no existing workspace should not create a local
    // workspace with the remote paths.
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree("/root_a", json!({ "file.txt": "" })).await;
    let project_a = Project::test(fs, ["/root_a".as_ref()], cx).await;

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project_a, window, cx));

    multi_workspace.update(cx, |mw, cx| {
        mw.open_sidebar(cx);
    });
    cx.run_until_parked();

    // Add a mock-remote group with no workspace as the second group.
    let remote_key = ProjectGroupKey::new(
        Some(RemoteConnectionOptions::Mock(
            remote::MockConnectionOptions { id: 1 },
        )),
        PathList::new(&[PathBuf::from("/remote/project")]),
    );
    multi_workspace.update(cx, |mw, _cx| {
        mw.test_add_project_group(ProjectGroup {
            key: remote_key.clone(),
            workspaces: Vec::new(),
            expanded: true,
        });
    });

    let workspace_a = multi_workspace.read_with(cx, |mw, _cx| mw.workspace().clone());

    // Close workspace A. The neighbor is the remote group with no workspace.
    // The fix should skip find_or_create_local_workspace and fall through
    // to creating an empty workspace instead.
    multi_workspace
        .update_in(cx, |mw, window, cx| {
            mw.remove(
                [workspace_a.clone()],
                RemovalIntent::CloseProject,
                window,
                cx,
            )
        })
        .await
        .expect("close_workspace should succeed");

    cx.run_until_parked();

    multi_workspace.update(cx, |mw, cx| {
        // The active workspace should NOT be a local workspace with the
        // remote paths. It should be an empty workspace (no worktrees).
        let workspaces: Vec<_> = mw.workspaces().cloned().collect();
        for ws in &workspaces {
            let key = ws.read(cx).project_group_key(cx);
            assert!(
                key.host().is_some()
                    || key.path_list().paths() != [PathBuf::from("/remote/project")],
                "remote neighbor should not have created a local workspace"
            );
        }
    });
}

#[gpui::test]
async fn test_remove_project_group_with_remote_neighbor_does_not_create_local_workspace(
    cx: &mut TestAppContext,
) {
    // Regression test: removing a project group whose neighboring group is
    // remote with no workspace should not create a local workspace with
    // the remote paths.
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree("/root_a", json!({ "file.txt": "" })).await;
    let project_a = Project::test(fs, ["/root_a".as_ref()], cx).await;

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project_a.clone(), window, cx));

    multi_workspace.update(cx, |mw, cx| {
        mw.open_sidebar(cx);
    });
    cx.run_until_parked();

    let key_a = project_a.read_with(cx, |p, cx| p.project_group_key(cx));

    // Add a mock-remote group with no workspace.
    let remote_key = ProjectGroupKey::new(
        Some(RemoteConnectionOptions::Mock(
            remote::MockConnectionOptions { id: 1 },
        )),
        PathList::new(&[PathBuf::from("/remote/project")]),
    );
    multi_workspace.update(cx, |mw, _cx| {
        mw.test_add_project_group(ProjectGroup {
            key: remote_key.clone(),
            workspaces: Vec::new(),
            expanded: true,
        });
    });

    // Remove the local group A. The neighbor is the remote group with no
    // workspace. The fix should skip find_or_create_local_workspace and
    // fall through to creating an empty workspace.
    multi_workspace
        .update_in(cx, |mw, window, cx| {
            mw.remove_project_group(&key_a, window, cx)
        })
        .await
        .expect("remove_project_group should succeed");

    cx.run_until_parked();

    multi_workspace.update(cx, |mw, cx| {
        let workspaces: Vec<_> = mw.workspaces().cloned().collect();
        for ws in &workspaces {
            let key = ws.read(cx).project_group_key(cx);
            assert!(
                key.host().is_some() || key.path_list().paths() != [PathBuf::from("/remote/project")],
                "remote neighbor should not have created a local workspace after remove_project_group"
            );
        }
    });
}

#[gpui::test]
async fn test_nearest_retained_workspace(cx: &mut TestAppContext) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree("/project-a", json!({})).await;
    fs.insert_tree("/project-b", json!({})).await;
    fs.insert_tree("/project-c", json!({})).await;
    fs.insert_tree("/project-d", json!({})).await;

    // These two projects create separate workspaces in the same project group. The second
    // workspace is activated after the first, making it the group's last active workspace.
    let project_a_1 = Project::test(fs.clone(), ["/project-a".as_ref()], cx).await;
    let project_a_2 = Project::test(fs.clone(), ["/project-a".as_ref()], cx).await;
    let project_b = Project::test(fs.clone(), ["/project-b".as_ref()], cx).await;
    let project_c = Project::test(fs.clone(), ["/project-c".as_ref()], cx).await;
    let project_d = Project::test(fs, ["/project-d".as_ref()], cx).await;
    let key_a = project_a_1.read_with(cx, |project, cx| project.project_group_key(cx));
    let key_b = project_b.read_with(cx, |project, cx| project.project_group_key(cx));
    let key_c = project_c.read_with(cx, |project, cx| project.project_group_key(cx));
    let key_d = project_d.read_with(cx, |project, cx| project.project_group_key(cx));

    let (multi_workspace, cx) = setup_multi_workspace(
        &[project_a_1, project_a_2, project_b, project_c, project_d],
        cx,
    );

    multi_workspace.update(cx, |multi_workspace, cx| {
        assert_eq!(
            multi_workspace.project_group_keys(),
            vec![key_d.clone(), key_c.clone(), key_b.clone(), key_a.clone()],
            "new project groups should be inserted before existing groups"
        );

        let group_c_index = multi_workspace
            .project_groups(cx)
            .iter()
            .position(|project_group| project_group.key == key_c)
            .expect("project group for project-c should exist");
        let workspace_b = multi_workspace
            .workspaces_for_project_group(&key_b, cx)
            .into_iter()
            .next()
            .expect("workspace for project-b should exist");
        let workspace_d = multi_workspace
            .workspaces_for_project_group(&key_d, cx)
            .into_iter()
            .next()
            .expect("workspace for project-d should exist");
        let retained_workspaces_a = multi_workspace
            .workspaces_for_project_group(&key_a, cx);
        assert_eq!(
            retained_workspaces_a.len(),
            2,
            "project group A should retain both workspaces"
        );
        let workspace_a_1 = retained_workspaces_a
            .first()
            .expect("project group A should have a retained workspace")
            .clone();
        let workspace_a_2 = multi_workspace
            .last_active_workspace_for_group(&key_a, cx)
            .expect("project group A should have a last active workspace");
        assert_ne!(
            workspace_a_1, workspace_a_2,
            "project group A's last active workspace should differ from its first retained workspace"
        );

        // Since Project Group B is the one after C, it is preferred over
        // Project Group D, even if they're at the same distance.
        assert_eq!(
            multi_workspace.nearest_retained_workspace(group_c_index, &[], cx),
            Some(workspace_b.clone()),
            "the following project group should be preferred at equal distance"
        );

        // With Project Group B being excluded, Project Group D is picked as it
        // is the one with the smallest distance.
        assert_eq!(
            multi_workspace.nearest_retained_workspace(
                group_c_index,
                std::slice::from_ref(&workspace_b),
                cx,
            ),
            Some(workspace_d.clone()),
            "the preceding project group should be used when the following workspace is excluded"
        );

        // With both adjacent Project Groups excluded, the search expands and
        // reaches Project A at distance 2 and prefers its last active workspace (A2)
        // over its first retained workspace (A1).
        assert_eq!(
            multi_workspace.nearest_retained_workspace(
                group_c_index,
                &[workspace_b.clone(), workspace_d.clone()],
                cx
            ),
            Some(workspace_a_2.clone()),
            "the farther group's last active workspace should be preferred"
        );

        // With the group's most recently activated workspace excluded, the
        // search falls back to the member activated before it.
        assert_eq!(
            multi_workspace.nearest_retained_workspace(
                group_c_index,
                &[
                    workspace_b.clone(),
                    workspace_d.clone(),
                    workspace_a_2.clone()
                ],
                cx
            ),
            Some(workspace_a_1.clone()),
            "the previously activated workspace should be used when the last active one is excluded"
        );

        // Excluding every neighboring workspace exhausts the search.
        assert_eq!(
            multi_workspace.nearest_retained_workspace(
                group_c_index,
                &[
                    workspace_b,
                    workspace_d,
                    workspace_a_1,
                    workspace_a_2,
                ],
                cx
            ),
            None,
            "no workspace should be returned when every candidate is excluded"
        );
    });
}

#[gpui::test]
async fn test_nearest_retained_workspace_skips_disconnected_workspace(cx: &mut TestAppContext) {
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree("/project-a", json!({})).await;
    fs.insert_tree("/project-b", json!({})).await;

    let project_a = Project::test(fs.clone(), ["/project-a".as_ref()], cx).await;
    let project_b = Project::test(fs, ["/project-b".as_ref()], cx).await;
    let key_a = project_a.read_with(cx, |project, cx| project.project_group_key(cx));
    let (multi_workspace, cx) = setup_multi_workspace(&[project_a.clone(), project_b.clone()], cx);

    project_b.update(cx, |project, cx| {
        project.mark_as_collab_for_testing();
        project.disconnected_from_host(cx);
    });
    cx.run_until_parked();

    multi_workspace.update(cx, |multi_workspace, cx| {
        let group_a_index = multi_workspace
            .project_groups(cx)
            .iter()
            .position(|group| group.key == key_a)
            .expect("project group A should exist");

        assert_eq!(
            multi_workspace.nearest_retained_workspace(group_a_index, &[], cx),
            None,
            "a disconnected workspace should not be selected as a fallback"
        );
    });
}

#[gpui::test]
async fn test_ssh_project_groups_keep_their_saved_workspaces(cx: &mut TestAppContext) {
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree("/project-a", json!({})).await;

    let project_a = Project::test(fs, ["/project-a".as_ref()], cx).await;
    let remote_paths = vec![PathBuf::from("/remote/project")];
    let host = RemoteConnectionOptions::Mock(remote::MockConnectionOptions { id: 1 });
    let remote_key = ProjectGroupKey::new(Some(host.clone()), PathList::new(&remote_paths));
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project_a, window, cx));

    multi_workspace.update(cx, |multi_workspace, cx| {
        multi_workspace.restore_project_groups(
            vec![SerializedProjectGroupState {
                key: remote_key.clone(),
                expanded: true,
            }],
            cx,
        );
        multi_workspace.remember_group_workspaces([(remote_key.clone(), WorkspaceId(22))]);

        // Another window doesn't take it while this one hasn't opened it.
        assert_eq!(
            multi_workspace.waiting_group_workspaces(cx),
            [WorkspaceId(22)]
        );
        // Opening the group in this window gets it back, also a second time.
        assert_eq!(
            multi_workspace.take_saved_workspace_for(Some(&host), &remote_paths, cx),
            Some(WorkspaceId(22))
        );
        assert_eq!(
            multi_workspace.take_saved_workspace_for(Some(&host), &remote_paths, cx),
            Some(WorkspaceId(22))
        );
        // One that takes the place of a project whose server ended comes
        // first, once.
        multi_workspace.reopen_with_saved_workspace(remote_paths.clone(), WorkspaceId(7));
        assert_eq!(
            multi_workspace.take_saved_workspace_for(Some(&host), &remote_paths, cx),
            Some(WorkspaceId(7))
        );
        assert_eq!(
            multi_workspace.take_saved_workspace_for(Some(&host), &remote_paths, cx),
            Some(WorkspaceId(22))
        );
        assert_eq!(
            multi_workspace.take_saved_workspace_for(Some(&host), &[PathBuf::from("/remote/other")], cx),
            None
        );

        // Another folder opening first leaves it waiting, and no other
        // window takes it meanwhile.
        multi_workspace.reopen_with_saved_workspace(remote_paths.clone(), WorkspaceId(8));
        assert_eq!(
            multi_workspace.waiting_group_workspaces(cx),
            [WorkspaceId(22), WorkspaceId(8)]
        );
        assert_eq!(
            multi_workspace.take_saved_workspace_for(Some(&host), &[PathBuf::from("/remote/other")], cx),
            None
        );
        assert_eq!(
            multi_workspace.take_saved_workspace_for(Some(&host), &remote_paths, cx),
            Some(WorkspaceId(8))
        );

        // A local project group has its own too, and one no longer in the
        // window keeps none.
        let local_paths = vec![PathBuf::from("/local/project")];
        let local_key = ProjectGroupKey::new(None, PathList::new(&local_paths));
        let gone_key = ProjectGroupKey::new(None, PathList::new(&[PathBuf::from("/local/gone")]));
        multi_workspace.restore_project_groups(
            vec![SerializedProjectGroupState {
                key: local_key.clone(),
                expanded: true,
            }],
            cx,
        );
        multi_workspace.remember_group_workspaces([
            (local_key, WorkspaceId(44)),
            (gone_key, WorkspaceId(55)),
        ]);
        let mut waiting = multi_workspace.waiting_group_workspaces(cx);
        waiting.sort();
        assert_eq!(waiting, [WorkspaceId(22), WorkspaceId(44)]);
        assert_eq!(
            multi_workspace.take_saved_workspace_for(None, &local_paths, cx),
            Some(WorkspaceId(44))
        );
        assert_eq!(
            multi_workspace.take_saved_workspace_for(Some(&host), &local_paths, cx),
            None
        );

        // A saved workspace a project of the window has now, as one whose
        // group took other folders since, isn't given out again.
        let project_a_paths = vec![PathBuf::from("/project-a")];
        let project_a_key = ProjectGroupKey::new(None, PathList::new(&project_a_paths));
        multi_workspace
            .workspace()
            .clone()
            .update(cx, |workspace, _| workspace.set_database_id(WorkspaceId(66)));
        multi_workspace.remember_group_workspaces([(project_a_key, WorkspaceId(66))]);
        assert_eq!(
            multi_workspace.take_saved_workspace_for(None, &project_a_paths, cx),
            None
        );
    });
}

/// Two new windows of a folder opening at the same time, whose reads of a
/// place both find the one saved workspace a closed window left: the second
/// claim fails, and that window reads again and takes no other's place.
#[gpui::test]
async fn test_two_new_windows_at_once_take_different_places(cx: &mut TestAppContext) {
    init_test(cx);
    let host = RemoteConnectionOptions::Ssh(remote::SshConnectionOptions {
        host: "two-at-once-host".into(),
        ..Default::default()
    });
    let folder = PathBuf::from("/two-at-once");
    let db = cx.update(|cx| WorkspaceDb::global(cx));
    let id = db.next_id().await.unwrap();
    db.save_workspace(SerializedWorkspace {
        id,
        paths: PathList::new(std::slice::from_ref(&folder)),
        identity_paths: None,
        location: SerializedWorkspaceLocation::Remote(host.clone()),
        center_group: Default::default(),
        window_bounds: None,
        bookmarks: Default::default(),
        breakpoints: Default::default(),
        display: None,
        docks: Default::default(),
        centered_layout: false,
        session_id: None,
        window_id: None,
        user_toolchains: Default::default(),
        recent_navigation_history: Default::default(),
    })
    .await;
    let place = |cx: &mut TestAppContext| {
        cx.spawn({
            let host = host.clone();
            let folder = folder.clone();
            async move |mut cx| {
                claim_remote_workspace_place(host, std::slice::from_ref(&folder), None, &mut cx)
                    .await
                    .unwrap()
            }
        })
    };
    let first = place(cx);
    let second = place(cx);
    let (first_position, first_place) = first.await;
    let (second_position, second_place) = second.await;
    assert_eq!(first_position.workspace_id, Some(id));
    assert!(first_place.is_held());
    assert_eq!(second_position.workspace_id, None);
    drop((first_place, second_place));
}

/// The place a new window holds while it connects goes over to the window's
/// own project without a gap, and stays held while the project tries again;
/// another window's project doesn't get it.
#[gpui::test]
async fn test_a_new_windows_project_takes_over_the_place_it_holds(cx: &mut TestAppContext) {
    init_test(cx);
    let host = RemoteConnectionOptions::Ssh(remote::SshConnectionOptions {
        host: "lend-test-host".into(),
        ..Default::default()
    });
    let folder = PathBuf::from("/lend-test");
    let db = cx.update(|cx| WorkspaceDb::global(cx));
    // A window of the folder that closed left its saved workspace.
    let id = db.next_id().await.unwrap();
    db.save_workspace(SerializedWorkspace {
        id,
        paths: PathList::new(std::slice::from_ref(&folder)),
        identity_paths: None,
        location: SerializedWorkspaceLocation::Remote(host.clone()),
        center_group: Default::default(),
        window_bounds: None,
        bookmarks: Default::default(),
        breakpoints: Default::default(),
        display: None,
        docks: Default::default(),
        centered_layout: false,
        session_id: None,
        window_id: None,
        user_toolchains: Default::default(),
        recent_navigation_history: Default::default(),
    })
    .await;
    let fs = FakeFs::new(cx.executor());
    let project = Project::test(fs.clone(), [], cx).await;
    let other_project = Project::test(fs, [], cx).await;
    let window = cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let other = cx.add_window(|window, cx| MultiWorkspace::test_new(other_project, window, cx));
    let open = cx
        .update(|cx| {
            remote_workspace_position_from_db(host.clone(), std::slice::from_ref(&folder), None, cx)
        })
        .await
        .unwrap();
    assert_eq!(open.workspace_id, Some(id));
    let mut place = cx.update(|cx| claim_saved_workspace_place(&open, cx));
    assert!(place.is_held());
    place.lend_to(window);
    let opening = cx.update(|cx| OpeningWorkspaces::global(cx));
    let own = async |window, cx: &mut TestAppContext| {
        own_remote_workspace(
            host.clone(),
            std::slice::from_ref(&folder),
            Some(id),
            window,
            &mut cx.to_async(),
        )
        .await
        .unwrap()
    };
    let (elsewhere, _, elsewhere_claim) = own(other, cx).await;
    assert_ne!(elsewhere, id);
    drop(elsewhere_claim);
    let (taken, serialized, claim) = own(window, cx).await;
    assert_eq!(taken, id);
    assert!(serialized.is_some());
    // Another open in the window meanwhile, as from its sidebar over the
    // same connection, takes a workspace of its own.
    let (second, _, second_claim) = own(window, cx).await;
    assert_ne!(second, id);
    drop(second_claim);
    // The open failed: its claim goes, and the window keeps the place for
    // the next try.
    drop(claim);
    assert!(opening.contains(&id));
    let (again, _, claim) = own(window, cx).await;
    assert_eq!(again, id);
    // This time the project opened: it is in the window with the saved
    // workspace and its claim went, while the window still lends the place;
    // a later open in the window takes another one.
    window
        .update(cx, |multi_workspace, _, cx| {
            multi_workspace
                .workspace()
                .update(cx, |workspace, _| workspace.set_database_id(id));
        })
        .unwrap();
    drop(claim);
    let (after, _, after_claim) = own(window, cx).await;
    assert_ne!(after, id);
    drop(after_claim);
    drop(place);
    assert!(!opening.contains(&id));
}

/// A second open of a folder in a window whose project shows a saved
/// workspace of it, as "Open in Claude Sidebar" while a click's open of the
/// folder went first, takes another: one for both would save over each
/// other.
#[gpui::test]
async fn test_a_second_open_in_a_window_takes_no_workspace_its_project_shows(
    cx: &mut TestAppContext,
) {
    init_test(cx);
    let host = RemoteConnectionOptions::Ssh(remote::SshConnectionOptions {
        host: "second-open-test-host".into(),
        ..Default::default()
    });
    let folder = PathBuf::from("/second-open-test");
    let db = cx.update(|cx| WorkspaceDb::global(cx));
    let id = db.next_id().await.unwrap();
    db.save_workspace(SerializedWorkspace {
        id,
        paths: PathList::new(std::slice::from_ref(&folder)),
        identity_paths: None,
        location: SerializedWorkspaceLocation::Remote(host.clone()),
        center_group: Default::default(),
        window_bounds: None,
        bookmarks: Default::default(),
        breakpoints: Default::default(),
        display: None,
        docks: Default::default(),
        centered_layout: false,
        session_id: None,
        window_id: None,
        user_toolchains: Default::default(),
        recent_navigation_history: Default::default(),
    })
    .await;
    let fs = FakeFs::new(cx.executor());
    let project = Project::test(fs, [], cx).await;
    let window = cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));
    // The first open is done: its project shows the saved workspace, and its
    // claim went.
    window
        .update(cx, |multi_workspace, _, cx| {
            multi_workspace
                .workspace()
                .update(cx, |workspace, _| workspace.set_database_id(id));
        })
        .unwrap();
    let (second, _, claim) = own_remote_workspace(
        host.clone(),
        std::slice::from_ref(&folder),
        None,
        window,
        &mut cx.to_async(),
    )
    .await
    .unwrap();
    assert_ne!(second, id);
    drop(claim);
    // An open that replaces the project, as from the recent projects while
    // it connects again, takes its saved workspace, also when its connection
    // came back meanwhile.
    window
        .update(cx, |multi_workspace, _, cx| {
            multi_workspace
                .workspace()
                .update(cx, |workspace, _| workspace.hand_over_saved_workspace(true));
        })
        .unwrap();
    let (replacing, _, _claim) = own_remote_workspace(
        host.clone(),
        std::slice::from_ref(&folder),
        Some(id),
        window,
        &mut cx.to_async(),
    )
    .await
    .unwrap();
    assert_eq!(replacing, id);
}

/// The same for a local folder: a second open of it in a window whose
/// project shows the folder's saved workspace takes another.
#[gpui::test]
async fn test_a_second_local_open_in_a_window_takes_no_workspace_its_project_shows(
    cx: &mut TestAppContext,
) {
    init_test(cx);
    let app_state = cx.update(AppState::test);
    let fs = app_state.fs.as_fake();
    fs.insert_tree(path!("/second-local"), json!({ "file.txt": "" }))
        .await;
    let folder = PathBuf::from(path!("/second-local"));
    let db = cx.update(|cx| WorkspaceDb::global(cx));
    let id = db.next_id().await.unwrap();
    db.save_workspace(SerializedWorkspace {
        id,
        paths: PathList::new(std::slice::from_ref(&folder)),
        identity_paths: None,
        location: SerializedWorkspaceLocation::Local,
        center_group: Default::default(),
        window_bounds: None,
        bookmarks: Default::default(),
        breakpoints: Default::default(),
        display: None,
        docks: Default::default(),
        centered_layout: false,
        session_id: None,
        window_id: None,
        user_toolchains: Default::default(),
        recent_navigation_history: Default::default(),
    })
    .await;
    let project = Project::test(app_state.fs.clone(), [folder.as_path()], cx).await;
    let window = cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));
    // The first open is done: its project shows the saved workspace, and its
    // claim went.
    window
        .update(cx, |multi_workspace, _, cx| {
            multi_workspace
                .workspace()
                .update(cx, |workspace, _| workspace.set_database_id(id));
        })
        .unwrap();
    cx.run_until_parked();
    let second = cx
        .update(|cx| {
            Workspace::new_local(
                vec![folder.clone()],
                app_state,
                Some(window),
                None,
                None,
                OpenMode::Add,
                cx,
            )
        })
        .await
        .unwrap();
    let second_id = second.workspace.read_with(cx, |workspace, _| workspace.database_id());
    assert_ne!(second_id, Some(id));
}

/// A dead project kept for its unsaved changes next to the one that took
/// its saved workspace has none; the group's saved workspace is the other's.
#[gpui::test]
async fn test_a_project_group_saves_the_workspace_its_live_project_has(cx: &mut TestAppContext) {
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree("/project-a", json!({})).await;
    let dead = Project::test(fs.clone(), ["/project-a".as_ref()], cx).await;
    let replacement = Project::test(fs, ["/project-a".as_ref()], cx).await;
    let key = dead.read_with(cx, |project, cx| project.project_group_key(cx));
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(dead, window, cx));
    multi_workspace.update(cx, |multi_workspace, cx| multi_workspace.open_sidebar(cx));
    cx.run_until_parked();
    multi_workspace.update_in(cx, |multi_workspace, window, cx| {
        let dead = multi_workspace.workspace().clone();
        dead.update(cx, |workspace, _| workspace.forget_database_id());
        let replacement = multi_workspace.test_add_workspace(replacement, window, cx);
        replacement.update(cx, |workspace, _| workspace.set_database_id(WorkspaceId(77)));
        assert_eq!(multi_workspace.workspaces().next(), Some(&dead));
        assert_eq!(multi_workspace.workspaces().count(), 2);
        assert_eq!(
            multi_workspace.group_workspace_id(&key, cx),
            Some(WorkspaceId(77))
        );
    });
}

#[gpui::test]
async fn test_restored_project_groups_are_told(cx: &mut TestAppContext) {
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree("/project-a", json!({})).await;

    let project_a = Project::test(fs, ["/project-a".as_ref()], cx).await;
    let key_a = project_a.read_with(cx, |project, cx| project.project_group_key(cx));
    let remote_key = ProjectGroupKey::new(
        Some(RemoteConnectionOptions::Mock(
            remote::MockConnectionOptions { id: 1 },
        )),
        PathList::new(&[PathBuf::from("/remote/project")]),
    );
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project_a, window, cx));
    let changes = std::rc::Rc::new(std::cell::Cell::new(0));
    let _subscription = cx.update(|_, cx| {
        let changes = changes.clone();
        cx.subscribe(&multi_workspace, move |_, event: &MultiWorkspaceEvent, _| {
            if matches!(event, MultiWorkspaceEvent::ProjectGroupsChanged) {
                changes.set(changes.get() + 1);
            }
        })
    });
    let groups = || {
        vec![
            SerializedProjectGroupState {
                key: key_a.clone(),
                expanded: true,
            },
            SerializedProjectGroupState {
                key: remote_key.clone(),
                expanded: true,
            },
        ]
    };

    // A group that came back is told, as one you remove later is.
    multi_workspace.update(cx, |multi_workspace, cx| {
        multi_workspace.restore_project_groups(groups(), cx);
    });
    cx.run_until_parked();
    assert_eq!(changes.get(), 1);

    // The same groups again change nothing.
    multi_workspace.update(cx, |multi_workspace, cx| {
        multi_workspace.restore_project_groups(groups(), cx);
    });
    cx.run_until_parked();
    assert_eq!(changes.get(), 1);
}

/// A new window of an SSH folder that another window shows takes its
/// position from a saved workspace of its own, not from that window's.
#[gpui::test]
async fn test_a_new_ssh_window_doesnt_take_another_windows_position(cx: &mut TestAppContext) {
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    let project = Project::test(fs, [], cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let host = RemoteConnectionOptions::Ssh(remote::SshConnectionOptions {
        host: "position-test-host".into(),
        ..Default::default()
    });
    let folder = PathBuf::from("/position-test");
    let db = cx.update(|_, cx| WorkspaceDb::global(cx));
    let id = db.next_id().await.unwrap();
    let bounds = gpui::WindowBounds::Windowed(gpui::Bounds {
        origin: gpui::point(gpui::px(123.), gpui::px(45.)),
        size: gpui::size(gpui::px(678.), gpui::px(456.)),
    });
    db.save_workspace(SerializedWorkspace {
        id,
        paths: PathList::new(std::slice::from_ref(&folder)),
        identity_paths: None,
        location: SerializedWorkspaceLocation::Remote(host.clone()),
        center_group: Default::default(),
        window_bounds: None,
        bookmarks: Default::default(),
        breakpoints: Default::default(),
        display: None,
        docks: Default::default(),
        centered_layout: false,
        session_id: None,
        window_id: None,
        user_toolchains: Default::default(),
        recent_navigation_history: Default::default(),
    })
    .await;
    // From outside the window, as Zed asks before it opens a new one.
    let position = |cx: &mut VisualTestContext| {
        TestAppContext::update(cx, |cx| {
            remote_workspace_position_from_db(host.clone(), std::slice::from_ref(&folder), None, cx)
        })
    };
    db.set_window_open_status(id, SerializedWindowBounds(bounds), uuid::Uuid::new_v4(), None)
        .await
        .unwrap();
    // No window shows it: the new window opens with it, where it was.
    let open = position(cx).await.unwrap();
    assert_eq!(open.window_bounds, Some(bounds));
    // Another window shows it.
    let workspace = multi_workspace.read_with(cx, |multi_workspace, _| {
        multi_workspace.workspace().clone()
    });
    workspace.update(cx, |workspace, _| workspace.set_database_id(id));
    let open = position(cx).await.unwrap();
    assert_ne!(open.window_bounds, Some(bounds));
}

/// A new SSH window takes no place another new window of the folder took
/// while it connects, nor, while the last session's windows come back, the
/// place of one of theirs.
#[gpui::test]
async fn test_a_new_ssh_window_takes_no_place_another_window_will_have(cx: &mut TestAppContext) {
    let app_state = cx.update(AppState::test);
    app_state.session.update(cx, |session, _| {
        session.replace_session_for_test(session::Session::test_with_old_session(
            "last-session".into(),
        ))
    });
    cx.update(|cx| AppState::set_global(app_state, cx));
    init_test(cx);
    let host = RemoteConnectionOptions::Ssh(remote::SshConnectionOptions {
        host: "place-test-host".into(),
        ..Default::default()
    });
    let folder = PathBuf::from("/place-test");
    let db = cx.update(|cx| WorkspaceDb::global(cx));
    let save = async |session_id: Option<&str>, x: f32| {
        let id = db.next_id().await.unwrap();
        db.save_workspace(SerializedWorkspace {
            id,
            paths: PathList::new(std::slice::from_ref(&folder)),
            identity_paths: None,
            location: SerializedWorkspaceLocation::Remote(host.clone()),
            center_group: Default::default(),
            window_bounds: None,
            bookmarks: Default::default(),
            breakpoints: Default::default(),
            display: None,
            docks: Default::default(),
            centered_layout: false,
            session_id: session_id.map(str::to_owned),
            window_id: None,
            user_toolchains: Default::default(),
            recent_navigation_history: Default::default(),
        })
        .await;
        let bounds = gpui::WindowBounds::Windowed(gpui::Bounds {
            origin: gpui::point(gpui::px(x), gpui::px(45.)),
            size: gpui::size(gpui::px(678.), gpui::px(456.)),
        });
        db.set_window_open_status(id, SerializedWindowBounds(bounds), uuid::Uuid::new_v4(), None)
            .await
            .unwrap();
        (id, bounds)
    };
    // A window of the last session, which hasn't come back yet, and one a
    // closed window left (saved last, as each save of the folder deletes
    // those).
    let (coming_back, coming_back_bounds) = save(Some("last-session"), 321.).await;
    let (closed_window, closed_bounds) = save(None, 123.).await;
    let position = |cx: &mut TestAppContext| {
        cx.update(|cx| {
            remote_workspace_position_from_db(host.clone(), std::slice::from_ref(&folder), None, cx)
        })
    };
    let open = position(cx).await.unwrap();
    assert_ne!(open.window_bounds, Some(coming_back_bounds));
    assert_eq!(open.window_bounds, Some(closed_bounds));
    assert_eq!(open.workspace_id, Some(closed_window));
    assert_ne!(open.workspace_id, Some(coming_back));
    // The new window connects; a second one takes another place.
    let place = cx.update(|cx| claim_saved_workspace_place(&open, cx));
    let second = position(cx).await.unwrap();
    assert_ne!(second.window_bounds, Some(closed_bounds));
    assert_eq!(second.workspace_id, None);
    drop(place);
    let third = position(cx).await.unwrap();
    assert_eq!(third.workspace_id, Some(closed_window));
}

/// Two projects of one folder in one window, as when two opens of the folder
/// ran at once: a save of one, which runs while its window is updated, keeps
/// the other's saved workspace.
#[gpui::test]
async fn test_a_save_keeps_the_saved_workspace_of_another_project_in_its_window(
    cx: &mut TestAppContext,
) {
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/twin"), json!({ "a.txt": "" })).await;
    let first = Project::test(fs.clone(), [path!("/twin").as_ref()], cx).await;
    let second = Project::test(fs, [path!("/twin").as_ref()], cx).await;
    let (multi_workspace, cx) = setup_multi_workspace(&[first, second], cx);
    let workspaces = multi_workspace.read_with(cx, |multi_workspace, _| {
        multi_workspace.workspaces().cloned().collect::<Vec<_>>()
    });
    assert_eq!(workspaces.len(), 2);
    let db = cx.update(|_, cx| WorkspaceDb::global(cx));
    let mut ids = Vec::new();
    for workspace in &workspaces {
        let id = db.next_id().await.unwrap();
        workspace.update(cx, |workspace, _| {
            workspace.set_database_id(id);
            // One Zed has one session.
            workspace.session_id = Some("one-session".to_string());
        });
        ids.push(id);
    }
    for workspace in workspaces.iter().rev() {
        let save = multi_workspace.update_in(cx, |_, window, cx| {
            workspace.update(cx, |workspace, cx| {
                workspace.serialize_workspace_internal(window, cx)
            })
        });
        save.await;
        cx.run_until_parked();
    }
    assert!(db.workspace_for_id(ids[0]).is_some());
    assert!(
        db.workspace_for_id(ids[1]).is_some(),
        "the other project's saved workspace stays"
    );
}

/// A project that opens behind the one in front (`OpenMode::Add`), as the
/// Claude sidebar opens the projects whose tabs from last time wait, leaves
/// the keys where they are while its saved pane and items come back. Until
/// 2026-11-19 each restored item and then the restored pane took them,
/// though nothing of that project is drawn, and what you typed went nowhere.
#[gpui::test]
async fn test_a_project_opened_behind_leaves_the_keys(cx: &mut TestAppContext) {
    init_test(cx);
    use crate::persistence::model::{SerializedItem, SerializedPane, SerializedPaneGroup};
    cx.update(|cx| crate::register_serializable_item::<TestItem>(cx));
    let app_state = cx.update(AppState::test);
    let fs = app_state.fs.as_fake();
    fs.insert_tree(path!("/in-front"), json!({ "file.txt": "" }))
        .await;
    fs.insert_tree(path!("/behind"), json!({ "file.txt": "" }))
        .await;
    let behind = PathBuf::from(path!("/behind"));
    let db = cx.update(|cx| WorkspaceDb::global(cx));
    let id = db.next_id().await.unwrap();
    db.save_workspace(SerializedWorkspace {
        id,
        paths: PathList::new(std::slice::from_ref(&behind)),
        identity_paths: None,
        location: SerializedWorkspaceLocation::Local,
        center_group: SerializedPaneGroup::Pane(SerializedPane::new(
            vec![SerializedItem::new("TestItem", 5, true, false)],
            true,
            0,
        )),
        window_bounds: None,
        bookmarks: Default::default(),
        breakpoints: Default::default(),
        display: None,
        docks: Default::default(),
        centered_layout: false,
        session_id: None,
        window_id: None,
        user_toolchains: Default::default(),
        recent_navigation_history: Default::default(),
    })
    .await;
    let project = Project::test(app_state.fs.clone(), [path!("/in-front").as_ref()], cx).await;
    let window = cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));
    // You type in the project in front.
    let (in_front, keys) = window
        .update(cx, |multi_workspace, window, cx| {
            let in_front = multi_workspace.workspace().clone();
            let pane = in_front.read(cx).active_pane().read(cx).focus_handle(cx);
            window.focus(&pane, cx);
            (in_front, pane)
        })
        .unwrap();
    cx.run_until_parked();

    let opened = cx
        .update(|cx| {
            Workspace::new_local_with_saved_workspace(
                vec![behind.clone()],
                Some(id),
                app_state,
                Some(window),
                None,
                None,
                OpenMode::Add,
                cx,
            )
        })
        .await
        .unwrap();
    cx.run_until_parked();
    window
        .update(cx, |multi_workspace, window, cx| {
            let restored = opened.workspace.read(cx).active_pane().read(cx).items_len();
            assert_eq!(restored, 1, "the saved item came back");
            assert!(multi_workspace.workspace() == &in_front);
            assert!(keys.is_focused(window));
        })
        .unwrap();
}
