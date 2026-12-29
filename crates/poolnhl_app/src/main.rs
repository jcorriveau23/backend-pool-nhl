use std::sync::Arc;

use poolnhl_infrastructure::{
    database_connection::DatabaseManager, jwt::CachedJwks, services::ServiceRegistry,
    settings::Settings,
};

use poolnhl_routing::router::ApplicationController;

#[tokio::main]
async fn main() {
    println!("Starting the application.");
    let settings = Settings::new().expect("Could not parse settings");

    // Make the database connection.
    let db = DatabaseManager::new_pool(
        settings.database.uri.as_str(),
        settings.database.name.as_str(),
    )
    .await
    .expect("Could not initialize the database");

    // query and cached the JSON Web key set fetch from hanko.
    // This will allow to validate the JWT sent to the application.
    let cached_jwks = Arc::new(
        CachedJwks::new(&settings.auth)
            .await
            .expect("Was not able to query the JWKS from hanko server."),
    );
    let services = ServiceRegistry::new(
        db,
        cached_jwks,
        settings.redis.uri.as_str(),
        &settings.push,
        // Blank reads as unset, which matters because the deploy file passes
        // `${SURVIVOR_JOBS_TOKEN:-}`: an empty secret must mean "this
        // deployment runs no jobs", never "the empty string opens the door".
        settings
            .jobs
            .token
            .clone()
            .filter(|token| !token.trim().is_empty()),
    )
    .await
    .expect("Could not initialize the services");
    services
        .pool_service
        .init_indexes()
        .await
        .expect("could not initialize indexes for pool service.");
    services
        .daily_leaders_service
        .init_indexes()
        .await
        .expect("could not initialize indexes for daily leaders service.");
    services
        .players_service
        .init_indexes()
        .await
        .expect("could not initialize indexes for players service.");
    // Two of these are unique indexes the survivor pool enforces its rules
    // with — one pick per date, and no reusing a team — rather than checking
    // for them in code a concurrent pick could race. The pool is unsafe to run
    // without them, so failing to build them stops the application.
    services
        .survivor_service
        .init_indexes()
        .await
        .expect("could not initialize indexes for survivor service.");

    /*
    One unique index, on the subscription endpoint: a browser re-subscribes on
    its own schedule with the same endpoint, and without it every notification
    would arrive two or three times.

    Fatal only when push is actually configured. A deployment with no key never
    writes that collection, and taking the whole site down over an index for a
    feature it does not run would be the wrong trade; one that *does* run push
    cannot be allowed to start without it, because the symptom is duplicate
    notifications on everybody's phone rather than anything that looks broken
    here.

    `eprintln!` rather than `tracing`, like the `expect`s above it: the
    subscriber is installed inside `ApplicationController::run`, below, so
    anything logged through tracing at this point goes nowhere.
    */
    if let Err(e) = services.push_service.init_indexes().await {
        if settings.push.private_key.is_some() {
            panic!("could not initialize indexes for push service: {e}");
        }
        eprintln!("could not initialize indexes for push service: {e}");
    }

    // Run the application.
    ApplicationController::run(settings, services).await;
}
