use laravel::Application;
use laravel::foundation::ApplicationBuilder;

laravel::db::migrations!(fn migrations = "database/migrations");

pub fn configure() -> ApplicationBuilder {
    Application::configure()
        .with_migrations(migrations())
        .with_config(|config, _| {
            // A single browser process. Logout and process exit revoke sessions;
            // never use a replayable client-side session for the owner.
            config.session.driver = laravel::config::session::Driver::Memory;
            config.session.cookie = "stashd_browser".into();
            config.session.http_only = true;
        })
        .with_auth(|auth, _| {
            auth.session::<laravel::model::Users<crate::browser::Owner>>();
        })
        .with_middleware(|middleware, _| {
            middleware.prepend(crate::browser::boundary);
        })
        .with_routing(|routing, _| {
            routing.health("/up");
            routing.web(crate::browser::routes);
        })
}
