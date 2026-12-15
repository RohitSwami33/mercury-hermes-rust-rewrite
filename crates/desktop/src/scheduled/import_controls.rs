use super::*;
use crate::{
    CronUi, Mercury, Message,
    interaction_tests::{click_label, element_texts, isolated_ui_test},
};

fn imported(root: &std::path::Path) -> (Store, Job) {
    let store = Store::open(root).unwrap();
    let job = store
        .stage_import(
            Draft {
                prompt: "Summarize".into(),
                schedule: "every 30m".into(),
                ..Draft::default()
            },
            Utc::now(),
        )
        .unwrap();
    (store, job)
}

#[test]
fn header_activates_the_reviewed_revision_and_disables_actions_during_saves() {
    isolated_ui_test(|| {
        let root = tempfile::tempdir().unwrap();
        let (store, job) = imported(root.path());
        let panel = Scheduled::new();
        let header = |busy: bool, job: &Job, label: &str| {
            let mut view = Scheduled::new();
            view.busy = busy;
            click_label(
                view.portal_detail_header(job, false)
                    .map(Message::Scheduled),
                label,
            )
        };
        let labels = element_texts(
            panel
                .portal_detail_header(&job, false)
                .map(Message::Scheduled),
        );
        assert!(!labels.iter().any(|s| s == "Run routine"));
        // The import has one play icon for activation, no separate Resume.
        assert_eq!(labels.iter().filter(|s| *s == "\u{eb2c}").count(), 1);
        assert!(matches!(
            header(false, &job, "Activate locally").as_slice(),
            [Message::Scheduled(Action::ActivateLocal(id, revision))]
                if id == &job.id && *revision == job.definition_revision
        ));
        assert!(matches!(header(false, &job, "\u{ea73}").as_slice(),
            [Message::Scheduled(Action::Edit(id))] if id == &job.id));
        assert!(matches!(header(false, &job, "\u{ea81}").as_slice(),
            [Message::Scheduled(Action::Delete(id))] if id == &job.id));
        for label in ["Activate locally", "\u{ea73}", "\u{ea81}"] {
            assert!(header(true, &job, label).is_empty(), "{label}");
        }

        let active = store
            .activate_import_locally(&job.id, job.definition_revision, Utc::now())
            .unwrap();
        assert!(matches!(header(false, &active, "Run now").as_slice(),
            [Message::Scheduled(Action::Trigger(id))] if id == &job.id));
        assert!(matches!(header(false, &active, "\u{ead1}").as_slice(),
            [Message::Scheduled(Action::Pause(id))] if id == &job.id));
        assert!(header(true, &active, "\u{ead1}").is_empty());
        assert!(header(true, &active, "Run now").is_empty());
        store.pause(&job.id, Utc::now()).unwrap();
        let paused = store.jobs().unwrap().pop().unwrap();
        assert!(matches!(header(false, &paused, "Run routine").as_slice(),
            [Message::Scheduled(Action::Trigger(id))] if id == &job.id));
    });
}

#[test]
fn sidebar_keeps_imports_in_review_until_activation() {
    isolated_ui_test(|| {
        let root = tempfile::tempdir().unwrap();
        let (store, job) = imported(root.path());
        let (mut app, _boot) = Mercury::new();
        app.scheduled.show_jobs(vec![job.clone()]);
        app.cron_ui.open = true;
        app.cron_ui.visible = 1;
        app.cron_ui.menu = Some("unrelated".into());
        app.cron_ui.peek = Some("unrelated".into());
        let labels = element_texts(app.cron_section());
        assert!(!labels.iter().any(|s| s == "Manage" || s == "No runs yet"));
        assert!(
            click_label(app.cron_section(), "Review")
                .iter()
                .any(|msg| matches!(msg, Message::Cron(CronUi::Manage(id)) if id == &job.id))
        );

        app.cron_ui.menu = Some(job.id.clone());
        app.cron_ui.peek = Some(job.id.clone());
        let labels = element_texts(app.cron_section());
        for label in ["Manage", "Delete", "No runs yet"] {
            assert!(labels.iter().any(|s| s == label), "{label}");
        }
        for label in ["Trigger now", "Pause", "Resume"] {
            assert!(!labels.iter().any(|s| s == label), "{label}");
        }

        let active = store
            .activate_import_locally(&job.id, job.definition_revision, Utc::now())
            .unwrap();
        app.scheduled.show_jobs(vec![active]);
        assert!(
            click_label(app.cron_section(), "Trigger now")
                .iter()
                .any(|msg| matches!(msg, Message::Cron(CronUi::Trigger(id)) if id == &job.id))
        );
        assert!(
            click_label(app.cron_section(), "Pause")
                .iter()
                .any(|msg| matches!(msg, Message::Cron(CronUi::Pause(id, true)) if id == &job.id))
        );
        store.pause(&job.id, Utc::now()).unwrap();
        app.scheduled.show_jobs(store.jobs().unwrap());
        assert!(
            click_label(app.cron_section(), "Resume")
                .iter()
                .any(|msg| matches!(msg, Message::Cron(CronUi::Pause(id, false)) if id == &job.id))
        );
    });
}
