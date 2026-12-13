//! End-to-end test suite for Bouedig.
//!
//! Drives a real headless Firefox (via geckodriver, started by
//! `just test-e2e`) against the production-style web bundle served by the
//! backend: app shell, recipe detail/edit/delete flows, photo upload and the
//! grouped shopping list. A browser-free test covers the API contract.
//!
//! Ports come from the environment (see `.env`):
//!   * `E2E_BACKEND_PORT` - test backend bind port, 0 = pick a free port
//!   * `E2E_GECKO_PORT`   - geckodriver started by `just test-e2e`

use std::net::SocketAddr;
use std::time::Duration;

use anyhow::Context;
use shared::{GroceryItem, Ingredient, InstructionStep, NewGroceryItem, Recipe, RecipeDetail, RecipeInput};
use thirtyfour::{By, Capabilities, Key, WebDriver};

fn env_port(name: &str, default: u16) -> u16 {
    std::env::var(name)
        .ok()
        .and_then(|p| p.parse().ok())
        .unwrap_or(default)
}

/// Start an isolated backend (temp SQLite, temp image dir, built web bundle)
/// and return its bound address. Auth is off — every existing flow test
/// relies on that; the auth test uses [`spawn_test_backend_with_password`].
async fn spawn_test_backend() -> anyhow::Result<SocketAddr> {
    spawn_test_backend_with_password(None).await
}

/// Same, with the household password configured (auth on).
async fn spawn_test_backend_with_password(password: Option<&str>) -> anyhow::Result<SocketAddr> {
    let config = backend::Config {
        addr: SocketAddr::from(([127, 0, 0, 1], env_port("E2E_BACKEND_PORT", 0))),
        db_url: String::new(),
        base_path: None,
        static_dir: Some(find_web_bundle()?),
        data_dir: std::env::temp_dir().join("unused"),
        // The browser import test fetches a loopback fixture page.
        import_allow_private: true,
        // No OpenRouter key in e2e: unclassified items simply stay in Other.
        openrouter_key: None,
        classifier_model: None,
        classifier_endpoint: None,
        vision_model: None,
        vision_endpoint: None,
        password: password.map(str::to_string),
        secure_cookies: false,
    };
    spawn_test_backend_with_config(config).await
}

/// Same, but the caller can take the server away mid-flow (offline-startup
/// coverage): the browser keeps the loaded app and its persisted caches
/// while every request starts failing.
async fn spawn_test_backend_with_shutdown(
) -> anyhow::Result<(SocketAddr, tokio::sync::watch::Sender<bool>)> {
    let config = backend::Config {
        addr: SocketAddr::from(([127, 0, 0, 1], env_port("E2E_BACKEND_PORT", 0))),
        db_url: String::new(),
        base_path: None,
        static_dir: Some(find_web_bundle()?),
        data_dir: std::env::temp_dir().join("unused"),
        import_allow_private: true,
        openrouter_key: None,
        classifier_model: None,
        classifier_endpoint: None,
        vision_model: None,
        vision_endpoint: None,
        password: None,
        secure_cookies: false,
    };
    let db_dir = tempfile::tempdir()?;
    let data_dir = tempfile::tempdir()?;
    let mut config = config;
    config.db_url = format!("sqlite://{}/bouedig-test.db?mode=rwc", db_dir.path().display());
    config.data_dir = data_dir.path().to_path_buf();
    let (addr, tx) = backend::spawn_server_with_shutdown(config).await?;
    std::mem::forget((db_dir, data_dir));
    Ok((addr, tx))
}

/// Same, with a vision endpoint (a local mock) so image import works.
async fn spawn_test_backend_with_vision(vision_endpoint: String) -> anyhow::Result<SocketAddr> {
    let config = backend::Config {
        addr: SocketAddr::from(([127, 0, 0, 1], env_port("E2E_BACKEND_PORT", 0))),
        db_url: String::new(),
        base_path: None,
        static_dir: Some(find_web_bundle()?),
        data_dir: std::env::temp_dir().join("unused"),
        import_allow_private: true,
        openrouter_key: Some("test-key".into()),
        classifier_model: None,
        classifier_endpoint: None,
        vision_model: Some("test-vision-model".into()),
        vision_endpoint: Some(vision_endpoint),
        password: None,
        secure_cookies: false,
    };
    spawn_test_backend_with_config(config).await
}

/// Fill in the per-test scratch paths of `config` and spawn the server.
/// The tempdirs are leaked on purpose: deleting them would race the server.
async fn spawn_test_backend_with_config(mut config: backend::Config) -> anyhow::Result<SocketAddr> {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::new("warn,backend=info,sqlx=warn"))
        .with_test_writer()
        .try_init();
    let db_dir = tempfile::tempdir()?;
    let data_dir = tempfile::tempdir()?;
    config.db_url = format!("sqlite://{}/bouedig-test.db?mode=rwc", db_dir.path().display());
    config.data_dir = data_dir.path().to_path_buf();
    let addr = backend::spawn_server(config).await?;
    std::mem::forget((db_dir, data_dir));
    Ok(addr)
}

/// Geckodriver host:port, started by `just test-e2e`.
fn webdriver_addr() -> String {
    format!("127.0.0.1:{}", env_port("E2E_GECKO_PORT", 4445))
}

fn webdriver_url() -> String {
    format!("http://{}", webdriver_addr())
}

/// The core browser journey: app shell, structured recipe creation via the
/// + FAB, detail view, functional edit, confirm-delete, and a grocery list
/// that only changes through explicit user actions.
#[tokio::test(flavor = "multi_thread")]
async fn recipe_detail_edit_delete_flow() -> anyhow::Result<()> {
    let addr = spawn_test_backend().await?;
    let base = format!("http://{addr}");
    let http = reqwest::Client::new();

    wait_for_port(&addr.to_string()).await?;
    wait_for_port(&webdriver_addr()).await?;
    let driver = open_headless_firefox().await?;
    let result = run_flow(&driver, &http, &base).await;
    let _ = driver.quit().await;
    result
}

async fn run_flow(driver: &WebDriver, http: &reqwest::Client, base: &str) -> anyhow::Result<()> {
    driver
        .goto(format!("{base}/"))
        .await
        .context("failed to load the web client")?;

    // -- 1. The app shell renders: wallpaper, bottom nav, tabs, title. ------
    assert_shell(driver).await?;

    driver
        .find(By::Id("recipe-grid"))
        .await
        .context("recipes grid did not render")?;

    // -- 2. The + FAB opens a menu; "Add manually" opens the add form. ------
    driver.find(By::Id("fab-add-recipe")).await?.click().await?;
    driver
        .find(By::Id("fab-menu-manual"))
        .await
        .context("+ menu did not open")?
        .click()
        .await?;
    wait_for_url_path(driver, "/add").await?;
    let name_input = driver
        .find(By::Id("recipe-name"))
        .await
        .context("the + FAB did not open the add-recipe form")?;
    name_input.send_keys("Pancakes").await?;

    // Create a section via its modal.
    click_scrolled(&driver, "add-section").await?;
    driver
        .find(By::Id("modal-section-name"))
        .await?
        .send_keys("Batter")
        .await?;
    click_scrolled(&driver, "modal-save").await?;
    driver
        .find(By::Id("ingredient-rows"))
        .await?
        .text()
        .await?
        .contains("Batter")
        .then_some(())
        .context("section 'Batter' did not appear after save")?;

    // Add ingredients through the ingredient modal (defaults to the last
    // section = Batter).
    add_ingredient_modal(driver, "200", "g", "Flour", "").await?;
    add_ingredient_modal(driver, "", "", "Milk", "").await?;

    // An invalid quantity must show an inline error and block the save.
    open_ingredient_modal(driver).await?;
    driver.find(By::Id("modal-qty")).await?.send_keys("0").await?;
    driver
        .find(By::Css("#modal-qty.invalid"))
        .await
        .context("invalid quantity does not turn the field red")?;
    driver
        .find(By::Css(".modal-error"))
        .await
        .context("quantity error message not shown while invalid")?;
    click_scrolled(driver, "modal-save").await?;
    driver
        .find(By::Id("modal-name"))
        .await
        .context("save must be blocked while the quantity is invalid")?;
    click_scrolled(driver, "modal-cancel").await?;

    // Instructions: one step per modal, then an instruction section and a
    // step inside it (the section select defaults to the last section).
    add_step_modal(driver, "Mix the batter", None).await?;
    add_step_section_modal(driver, "Cooking").await?;
    add_step_modal(driver, "Cook in a hot pan", Some("Cooking")).await?;

    // Meta fields between instructions and the photo.
    driver
        .find(By::Id("recipe-yield"))
        .await?
        .send_keys("4 pancakes")
        .await?;
    driver
        .find(By::Id("recipe-source"))
        .await?
        .send_keys("Grandma")
        .await?;
    driver
        .find(By::Id("recipe-notes"))
        .await?
        .send_keys("Best eaten warm")
        .await?;

    click_scrolled(&driver, "recipe-submit").await?;

    // -- 3. The detail view shows the structured recipe. --------------------
    wait_for_url_path_prefix(driver, "/recipe/").await?;
    let detail_url = driver.current_url().await?;
    let id: i64 = detail_url
        .path()
        .rsplit('/')
        .next()
        .and_then(|s| s.parse().ok())
        .context("detail url does not contain a recipe id")?;
    if let Err(err) = assert_detail_view(
        driver,
        "Pancakes",
        &["Mix the batter", "Cook in a hot pan"],
    )
    .await
    {
        let src = driver.source().await.unwrap_or_default();
        anyhow::bail!("detail view incomplete after creation ({err}); page source:\n{src}");
    }

    // -- 4. Functional edit via the pencil button. --------------------------
    driver.find(By::Id("hdr-edit")).await?.click().await?;
    wait_for_url_path(driver, &format!("/edit/{id}")).await?;
    let name_input = driver
        .find(By::Id("recipe-name"))
        .await
        .context("edit form did not open")?;
    let prefilled = name_input.value().await?.unwrap_or_default();
    anyhow::ensure!(
        prefilled == "Pancakes",
        "edit form should be prefilled, got '{prefilled}'"
    );
    // Tap an ingredient row -> prefilled edit modal -> change its prep.
    let rows_before = ingredient_row_texts(driver).await?;
    anyhow::ensure!(
        rows_before.iter().any(|t| t.contains("200 g Flour")),
        "prefilled ingredient list wrong: {rows_before:?}"
    );
    let flour_row = driver
        .find(By::XPath(
            "//div[contains(@class, 'ingredient-row') and contains(., 'Flour')]",
        ))
        .await?;
    flour_row.click().await?;
    let name_field = driver
        .find(By::Id("modal-name"))
        .await
        .context("ingredient edit modal did not open")?;
    let prefilled_name = name_field.value().await?.unwrap_or_default();
    anyhow::ensure!(
        prefilled_name == "Flour",
        "modal should be prefilled with 'Flour', got '{prefilled_name}'"
    );
    let qty_prefill = driver
        .find(By::Id("modal-qty"))
        .await?
        .value()
        .await?
        .unwrap_or_default();
    anyhow::ensure!(
        qty_prefill == "200",
        "modal qty should be prefilled with '200', got '{qty_prefill}'"
    );
    driver
        .find(By::Id("modal-prep"))
        .await?
        .send_keys("sifted")
        .await?;
    click_scrolled(&driver, "modal-save").await?;
    let rows_after = ingredient_row_texts(driver).await?;
    anyhow::ensure!(
        rows_after
            .iter()
            .any(|t| t.contains("200 g Flour") && t.contains("sifted")),
        "edited prep missing after modal save: {rows_after:?}"
    );

    // Delete the second step through its × button, then save.
    let steps_before = step_texts(driver).await?;
    anyhow::ensure!(steps_before.len() == 2, "expected 2 steps, got {steps_before:?}");
    driver
        .find(By::Css("#step-rows .step-row .row-actions .row-btn.danger"))
        .await?
        .click()
        .await?;
    let steps_after = step_texts(driver).await?;
    anyhow::ensure!(
        steps_after.len() == 1,
        "step was not deleted, still {steps_after:?}"
    );
    // Clear and rename (send_keys appends, so select-all first).
    name_input.clear().await?;
    name_input.send_keys("Pancakes Deluxe").await?;
    click_scrolled(&driver, "recipe-submit").await?;
    wait_for_url_path_prefix(driver, "/recipe/").await?;
    if let Err(err) = assert_detail_view(driver, "Pancakes Deluxe", &["Cook in a hot pan"]).await {
        let src = driver.source().await.unwrap_or_default();
        anyhow::bail!("detail view incomplete after edit ({err}); page source:\n{src}");
    }
    poll_detail(http, base, id, "Pancakes Deluxe").await?;

    // -- 5. The shopping list is untouched by recipe creation. --------------
    driver
        .find(By::Id("nav-grocery"))
        .await?
        .click()
        .await?;
    wait_for_url_path(driver, "/grocery").await?;
    let src = driver.source().await?;
    anyhow::ensure!(
        src.contains("grocery list is empty"),
        "recipe ingredients must not be auto-added; source:\n{src}"
    );

    // Manual add: Enter submits; the add sheet has no group field anymore.
    // Every successful add closes the dialog.
    open_grocery_add_sheet(driver).await?;
    let input = driver.find(By::Id("grocery-input")).await?;
    input.send_keys("Bananas").await?;
    input.send_keys("\u{E007}").await?;
    wait_for_gone(driver, ".add-dialog")
        .await
        .context("add dialog must close after an add")?;
    driver
        .find(By::XPath("//li[contains(., 'Bananas')]"))
        .await
        .context("manually added item did not appear in the UI")?;
    poll_grocery(&http, base, "Bananas", None).await?;

    // Suggestions: typing a prefix of an on-list item offers it in the
    // dropdown, and TAPPING the suggestion adds it directly — no Add click,
    // no Enter — and closes the dialog.
    open_grocery_add_sheet(driver).await?;
    let input = driver.find(By::Id("grocery-input")).await?;
    input.send_keys("Bana").await?;
    let mut suggestion = None;
    for _ in 0..25 {
        if let Ok(el) = driver.find(By::Css(".suggestions .suggestion")).await {
            suggestion = Some(el);
            break;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let suggestion =
        suggestion.context("no suggestion dropdown for a typed prefix")?;
    let text = suggestion.text().await?;
    anyhow::ensure!(
        text.to_lowercase().contains("banana"),
        "unexpected suggestion text: {text}"
    );
    suggestion.click().await?;
    // The pick adds into the same row — implicit 1 + 1 = 2 — and closes the
    // dialog.
    let mut merged = false;
    for _ in 0..50 {
        let items: Vec<GroceryItem> = http
            .get(format!("{base}/api/grocery"))
            .send()
            .await?
            .json()
            .await?;
        let rows: Vec<&GroceryItem> =
            items.iter().filter(|i| i.name == "Bananas").collect();
        if rows.len() == 1 && rows[0].quantity == Some(2.0) {
            merged = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    anyhow::ensure!(
        merged,
        "tapping the suggestion must merge into one row of 2"
    );
    wait_for_gone(driver, ".add-dialog")
        .await
        .context("add dialog must close after a suggestion tap")?;

    // -- 6. Confirm-delete removes the recipe. ------------------------------
    driver
        .find(By::Id("nav-recipes"))
        .await?
        .click()
        .await?;
    wait_for_url_path(driver, "/").await?;
    driver
        .find(By::XPath(
            "//div[contains(@class, 'recipe-card-name') and contains(., 'Pancakes Deluxe')]",
        ))
        .await?
        .click()
        .await?;
    wait_for_url_path_prefix(driver, "/recipe/").await?;
    driver
        .find(By::Id("hdr-delete"))
        .await?
        .click()
        .await?;
    driver
        .find(By::Css(".dialog"))
        .await
        .context("delete confirmation dialog did not appear")?;
    driver.find(By::Id("cancel-delete")).await?.click().await?;
    let src = driver.source().await?;
    anyhow::ensure!(
        src.contains("Pancakes Deluxe"),
        "cancel must not delete the recipe"
    );
    driver.find(By::Id("hdr-delete")).await?.click().await?;
    driver.find(By::Id("confirm-delete")).await?.click().await?;
    wait_for_url_path(driver, "/").await?;
    let src = driver.source().await?;
    anyhow::ensure!(
        !src.contains("Pancakes Deluxe"),
        "deleted recipe still visible in the grid"
    );
    // And it is gone from the database too.
    for _ in 0..50 {
        let recipes: Vec<Recipe> = http
            .get(format!("{base}/api/recipes"))
            .send()
            .await?
            .json()
            .await?;
        if recipes.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let recipes: Vec<Recipe> = http
        .get(format!("{base}/api/recipes"))
        .send()
        .await?
        .json()
        .await?;
    anyhow::ensure!(recipes.is_empty(), "deleted recipe still in the database");

    Ok(())
}

/// Photo upload flow: a photo picked in the form is stored as full-res +
/// compressed thumbnail, served by the backend and shown in the detail view.
#[tokio::test(flavor = "multi_thread")]
async fn photo_upload_reaches_detail_and_database() -> anyhow::Result<()> {
    let addr = spawn_test_backend().await?;
    let base = format!("http://{addr}");
    let http = reqwest::Client::new();

    // A small valid PNG on disk, selectable by the browser.
    let png_path = std::env::temp_dir().join("bouedig-e2e-photo.png");
    std::fs::write(&png_path, tiny_png()).context("failed to write test photo")?;

    wait_for_port(&addr.to_string()).await?;
    wait_for_port(&webdriver_addr()).await?;
    let driver = open_headless_firefox().await?;
    let result = (|| async {
        driver.goto(format!("{base}/")).await?;
        driver.find(By::Id("fab-add-recipe")).await?.click().await?;
        driver.find(By::Id("fab-menu-manual")).await?.click().await?;
        driver
            .find(By::Id("recipe-name"))
            .await?
            .send_keys("Photo Cake")
            .await?;
        add_ingredient_modal(&driver, "", "", "Cocoa", "").await?;
        // Set the file input directly (WebDriver standard behaviour).
        driver
            .find(By::Id("recipe-photo"))
            .await?
            .send_keys(png_path.to_str().unwrap())
            .await?;
        click_scrolled(&driver, "recipe-submit").await?;

        // The detail view renders the full-resolution photo.
        wait_for_url_path_prefix(&driver, "/recipe/").await?;
        if let Err(err) = driver.find(By::Css(".detail-photo img")).await {
            let src = driver.source().await.unwrap_or_default();
            anyhow::bail!("detail photo missing after submission ({err}); page source:\n{src}");
        }

        // Database: both image variants exist and are served.
        let detail_url = driver.current_url().await?;
        let id: i64 = detail_url
            .path()
            .rsplit('/')
            .next()
            .and_then(|s| s.parse().ok())
            .context("detail url does not contain a recipe id")?;
        let detail = poll_detail_full(&http, &base, id).await?;
        let image = detail.image.context("full-res image url missing")?;
        let thumb = detail.thumb.context("thumbnail url missing")?;
        for (label, url) in [("full-res", &image), ("thumb", &thumb)] {
            let resp = http.get(format!("{base}{url}")).send().await?;
            let status = resp.status();
            let content_type = resp.headers().get("content-type").cloned();
            anyhow::ensure!(
                status.is_success()
                    && content_type.is_some_and(|c| c.to_str().unwrap().starts_with("image/")),
                "{label} image {url} not served correctly ({status})"
            );
        }
        anyhow::ensure!(image != thumb, "thumb must be a separate file");
        Ok(())
    })()
    .await;
    let _ = driver.quit().await;
    result
}

/// Browser-free API contract test: structured create/update/delete plus a
/// grocery list that only changes through explicit calls.
#[tokio::test(flavor = "multi_thread")]
async fn api_round_trip_recipe_crud() -> anyhow::Result<()> {
    let addr = spawn_test_backend().await?;
    let base = format!("http://{addr}");
    let http = reqwest::Client::new();

    // Create (structured).
    let status = http
        .post(format!("{base}/api/recipes"))
        .json(&RecipeInput {
            name: "Stew".into(),
            sections: vec!["Base".into()],
            ingredients: vec![
                Ingredient {
                    quantity: Some(300.0),
                    unit: Some("ml".into()),
                    name: "water".into(),
                    prep: None,
                    section: Some("Base".into()),
                },
                Ingredient {
                    quantity: None,
                    unit: None,
                    name: "salt".into(),
                    prep: Some("to taste".into()),
                    section: None,
                },
            ],
            instructions: vec![
                InstructionStep { text: "Boil water".into(), section: None },
                InstructionStep { text: "Add salt".into(), section: None },
            ],
            instruction_sections: vec![],
            notes: "Tastes better the next day.".into(),
            yield_amount: "4 bowls".into(),
            source: "Old family cookbook".into(),
        })
        .send()
        .await?
        .status();
    assert_eq!(status, 201, "POST /api/recipes must return 201");

    // The shopping list must NOT receive recipe ingredients.
    let grocery: Vec<GroceryItem> = http
        .get(format!("{base}/api/grocery"))
        .send()
        .await?
        .json()
        .await?;
    anyhow::ensure!(
        grocery.is_empty(),
        "ingredients leaked into the grocery list: {grocery:?}"
    );

    // Detail round-trip.
    let recipes: Vec<Recipe> = http
        .get(format!("{base}/api/recipes"))
        .send()
        .await?
        .json()
        .await?;
    let id = recipes[0].id;
    let detail = poll_detail_full(&http, &base, id).await?;
    assert_eq!(detail.name, "Stew");
    assert_eq!(detail.sections, vec!["Base"]);
    assert_eq!(detail.ingredients.len(), 2);
    assert_eq!(detail.ingredients[1].prep.as_deref(), Some("to taste"));
    assert_eq!(
        detail.instructions,
        vec![
            InstructionStep { text: "Boil water".into(), section: None },
            InstructionStep { text: "Add salt".into(), section: None },
        ]
    );
    assert_eq!(detail.instruction_sections, Vec::<String>::new());
    assert_eq!(detail.notes, "Tastes better the next day.");
    assert_eq!(detail.yield_amount, "4 bowls");
    assert_eq!(detail.source, "Old family cookbook");

    // Update (multipart PUT).
    let boundary = "e2eUpDbNd";
    let payload = concat!(
        "--e2eUpDbNd\r\n",
        "Content-Disposition: form-data; name=\"name\"\r\n\r\n",
        "Better Stew\r\n",
        "--e2eUpDbNd\r\n",
        "Content-Disposition: form-data; name=\"ingredients\"\r\n\r\n",
        "[{\"quantity\":2,\"unit\":\"g\",\"name\":\"carrot\",\"prep\":\"grated\"}]\r\n",
        "--e2eUpDbNd\r\n",
        "Content-Disposition: form-data; name=\"instructions\"\r\n\r\n",
        "[{\"text\":\"chop\",\"section\":\"Prep\"}]\r\n",
        "--e2eUpDbNd\r\n",
        "Content-Disposition: form-data; name=\"instruction_sections\"\r\n\r\n",
        "[\"Prep\"]\r\n",
        "--e2eUpDbNd\r\n",
        "Content-Disposition: form-data; name=\"notes\"\r\n\r\n",
        "Updated notes\r\n",
        "--e2eUpDbNd--\r\n",
    );
    let updated: RecipeDetail = http
        .put(format!("{base}/api/recipes/{id}"))
        .header("content-type", format!("multipart/form-data; boundary={boundary}"))
        .body(payload)
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(updated.name, "Better Stew");
    assert_eq!(updated.ingredients.len(), 1);
    assert_eq!(updated.ingredients[0].name, "carrot");
    assert_eq!(
        updated.instructions,
        vec![InstructionStep { text: "chop".into(), section: Some("Prep".into()) }]
    );
    assert_eq!(updated.instruction_sections, vec!["Prep"]);
    assert_eq!(updated.notes, "Updated notes");
    // Meta fields not present in the PUT are cleared.
    assert_eq!(updated.yield_amount, "");

    // Delete.
    let status = http
        .delete(format!("{base}/api/recipes/{id}"))
        .send()
        .await?
        .status();
    assert_eq!(status, 204);
    let status = http
        .get(format!("{base}/api/recipes/{id}"))
        .send()
        .await?
        .status();
    assert_eq!(status, 404);

    // Grocery manual add still works; the bought toggle deletes the item.
    let item: GroceryItem = http
        .post(format!("{base}/api/grocery"))
        .json(&NewGroceryItem { name: "Potatoes".into(), category: None, quantity: None, unit: None, note: None })
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(item.category, shared::DEFAULT_CATEGORY);
    let status = http
        .patch(format!("{base}/api/grocery/{}", item.id))
        .json(&shared::GroceryUpdate { bought: true })
        .send()
        .await?
        .status();
    assert_eq!(status, 204, "toggling to bought must delete the item");
    for _ in 0..50 {
        let grocery: Vec<GroceryItem> = http
            .get(format!("{base}/api/grocery"))
            .send()
            .await?
            .json()
            .await?;
        if grocery.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let grocery: Vec<GroceryItem> = http
        .get(format!("{base}/api/grocery"))
        .send()
        .await?
        .json()
        .await?;
    anyhow::ensure!(
        grocery.is_empty(),
        "toggled item must be gone from the database: {grocery:?}"
    );

    // Invalid payloads are rejected with 4xx, not 5xx.
    let status = http
        .post(format!("{base}/api/recipes"))
        .json(&RecipeInput {
            name: "  ".into(),
            sections: vec![],
            ingredients: vec![],
            instructions: vec![],
            instruction_sections: vec![],
            notes: String::new(),
            yield_amount: String::new(),
            source: String::new(),
        })
        .send()
        .await?
        .status();
    assert!(
        status.is_client_error(),
        "empty recipe name must be rejected, got {status}"
    );

    Ok(())
}

/// Drag & drop: dragging a step's ≡ handle below the next step reorders the
/// list (mouse action chain; pointer events power the real interaction).
#[tokio::test(flavor = "multi_thread")]
async fn drag_reorders_steps() -> anyhow::Result<()> {
    let addr = spawn_test_backend().await?;
    let base = format!("http://{addr}");
    let http = reqwest::Client::new();

    // Create a recipe with two steps directly through the API.
    let status = http
        .post(format!("{base}/api/recipes"))
        .json(&RecipeInput {
            name: "Sortable".into(),
            sections: vec![],
            ingredients: vec![],
            instructions: vec![
                InstructionStep { text: "First step".into(), section: None },
                InstructionStep { text: "Second step".into(), section: None },
            ],
            instruction_sections: vec![],
            notes: String::new(),
            yield_amount: String::new(),
            source: String::new(),
        })
        .send()
        .await?
        .status();
    assert_eq!(status, 201);

    wait_for_port(&webdriver_addr()).await?;
    let driver = open_headless_firefox().await?;
    let result = (|| async {
        let recipes: Vec<Recipe> = http
            .get(format!("{base}/api/recipes"))
            .send()
            .await?
            .json()
            .await?;
        let id = recipes[0].id;
        driver.goto(format!("{base}/edit/{id}")).await?;
        wait_for_url_path(&driver, &format!("/edit/{id}")).await?;

        let before = step_texts(&driver).await?;
        anyhow::ensure!(
            before == vec!["First step", "Second step"],
            "unexpected initial steps: {before:?}"
        );

        // Drag the first step's handle ~1.5 rows down.
        let handle = driver
            .find(By::Id("drag-handle-0"))
            .await
            .context("drag handle for the first step missing")?;
        let height = handle.rect().await?.height;
        driver
            .action_chain()
            .move_to_element_center(&handle)
            .click_and_hold()
            .move_by_offset(0, (height * 1.5) as i64)
            .release()
            .perform()
            .await?;
        tokio::time::sleep(Duration::from_millis(400)).await;

        let after = step_texts(&driver).await?;
        anyhow::ensure!(
            after == vec!["Second step", "First step"],
            "drag did not reorder steps: {after:?}"
        );
        Ok(())
    })()
    .await;
    let _ = driver.quit().await;
    result
}

/// The editor's drag handles must own the whole touch gesture: without
/// `touch-action: none` Android steals the drag for page scrolling and
/// rows cannot be moved on a phone (feedback #9).
#[tokio::test(flavor = "multi_thread")]
async fn editor_drag_handles_own_the_touch_gesture() -> anyhow::Result<()> {
    let addr = spawn_test_backend().await?;
    let base = format!("http://{addr}");
    let http = reqwest::Client::new();

    let status = http
        .post(format!("{base}/api/recipes"))
        .json(&RecipeInput {
            name: "Touchable".into(),
            sections: vec![],
            ingredients: vec![Ingredient {
                quantity: Some(200.0),
                unit: Some("g".into()),
                name: "Flour".into(),
                prep: None,
                section: None,
            }],
            instructions: vec![InstructionStep { text: "Mix.".into(), section: None }],
            instruction_sections: vec![],
            notes: String::new(),
            yield_amount: String::new(),
            source: String::new(),
        })
        .send()
        .await?
        .status();
    assert_eq!(status, 201);
    let recipes: Vec<Recipe> = http
        .get(format!("{base}/api/recipes"))
        .send()
        .await?
        .json()
        .await?;
    let id = recipes[0].id;

    wait_for_port(&webdriver_addr()).await?;
    let driver = open_headless_firefox().await?;
    let result = (|| async {
        driver.goto(format!("{base}/edit/{id}")).await?;
        wait_for_url_path(&driver, &format!("/edit/{id}")).await?;

        // Poll until the editor renders its rows, then insist every
        // handle (ingredients, sections, steps) computes touch-action:
        // none so a touch drag never becomes a scroll.
        let mut verdict = None;
        for _ in 0..50 {
            let summary = driver
                .execute(
                    "const handles = document.querySelectorAll('.row-btn.drag-handle');
                     const bad = [...handles].filter(
                         el => getComputedStyle(el).touchAction !== 'none').length;
                     return `${handles.length}:${bad}`;",
                    Vec::<serde_json::Value>::new(),
                )
                .await?
                .json()
                .as_str()
                .context("touch-action summary not a string")?
                .to_string();
            let (total, bad) = summary
                .split_once(':')
                .context("unexpected touch-action summary {summary:?}")?;
            if total.parse::<usize>().unwrap_or(0) > 0 {
                verdict = Some(bad.parse::<i64>().unwrap_or(-1));
                break;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        let bad = verdict.context("no drag handles rendered on the edit page")?;
        anyhow::ensure!(bad == 0, "{bad} drag handles would scroll on touch");
        Ok(())
    })()
    .await;
    let _ = driver.quit().await;
    result
}

/// Back navigation: opening a recipe from the meal plan and tapping the
/// detail header's back arrow returns to the plan — not the recipes tab
/// (feedback #11).
#[tokio::test(flavor = "multi_thread")]
async fn detail_back_from_plan_returns_to_plan() -> anyhow::Result<()> {
    let addr = spawn_test_backend().await?;
    let base = format!("http://{addr}");
    let http = reqwest::Client::new();

    let status = http
        .post(format!("{base}/api/recipes"))
        .json(&RecipeInput {
            name: "Plan Loaf".into(),
            sections: vec![],
            ingredients: vec![],
            instructions: vec![],
            instruction_sections: vec![],
            notes: String::new(),
            yield_amount: String::new(),
            source: String::new(),
        })
        .send()
        .await?
        .status();
    assert_eq!(status, 201);
    let recipes: Vec<Recipe> = http
        .get(format!("{base}/api/recipes"))
        .send()
        .await?
        .json()
        .await?;
    let recipe_id = recipes[0].id;
    let status = http
        .post(format!("{base}/api/meal-plan"))
        .json(&serde_json::json!({
            "date": initial_plan_week()[1],
            "recipe_id": recipe_id,
        }))
        .send()
        .await?
        .status();
    assert_eq!(status, 201);

    wait_for_port(&webdriver_addr()).await?;
    let driver = open_headless_firefox().await?;
    let result = (|| async {
        driver.goto(format!("{base}/meal-plan")).await?;
        wait_for_url_path(&driver, "/meal-plan").await?;
        wait_for_plan_render(&driver).await?;

        let mut card = None;
        for _ in 0..50 {
            if let Ok(el) = driver.find(By::Css(".plan-card")).await {
                card = Some(el);
                break;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        card.context("planned recipe card did not render")?
            .click()
            .await?;
        wait_for_url_path(&driver, &format!("/recipe/{recipe_id}")).await?;

        driver.find(By::Id("hdr-back")).await?.click().await?;
        wait_for_url_path(&driver, "/meal-plan").await?;
        Ok(())
    })()
    .await;
    let _ = driver.quit().await;
    result
}

/// Unit and quantity inputs behave on mobile keyboards: units never get
/// capitalized, quantities open the number pad (feedback #12/#13).
#[tokio::test(flavor = "multi_thread")]
async fn editor_field_input_attributes() -> anyhow::Result<()> {
    let addr = spawn_test_backend().await?;
    let base = format!("http://{addr}");
    let http = reqwest::Client::new();

    let status = http
        .post(format!("{base}/api/recipes"))
        .json(&RecipeInput {
            name: "Attributed".into(),
            sections: vec![],
            ingredients: vec![],
            instructions: vec![],
            instruction_sections: vec![],
            notes: String::new(),
            yield_amount: String::new(),
            source: String::new(),
        })
        .send()
        .await?
        .status();
    assert_eq!(status, 201);
    let recipes: Vec<Recipe> = http
        .get(format!("{base}/api/recipes"))
        .send()
        .await?
        .json()
        .await?;
    let id = recipes[0].id;

    wait_for_port(&webdriver_addr()).await?;
    let driver = open_headless_firefox().await?;
    let result = (|| async {
        driver.goto(format!("{base}/edit/{id}")).await?;
        wait_for_url_path(&driver, &format!("/edit/{id}")).await?;
        driver.find(By::Id("add-ingredient")).await?.click().await?;
        for _ in 0..25 {
            if driver.find(By::Id("modal-unit")).await.is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }

        let summary = driver
            .execute(
                "const qty = document.getElementById('modal-qty');
                 const unit = document.getElementById('modal-unit');
                 const checks = [
                     ['qty.inputMode', qty && qty.inputMode],
                     ['unit.autocapitalize', unit && unit.autocapitalize],
                     ['unit.autocorrect', unit && unit.getAttribute('autocorrect')],
                 ];
                 // autocapitalize off reflects as none per the HTML spec.
                 return checks.filter(([, v]) => !['decimal', 'off', 'none'].includes(v))
                     .map(([k, v]) => k + '=' + v).join(',');",
                Vec::<serde_json::Value>::new(),
            )
            .await?
            .json()
            .as_str()
            .context("attribute summary not a string")?
            .to_string();
        anyhow::ensure!(summary.is_empty(), "editor field attributes wrong: {summary}");

        // The grocery add sheet's unit field has the same keyboard rules.
        driver.find(By::Id("nav-grocery")).await?.click().await?;
        wait_for_url_path(&driver, "/grocery").await?;
        open_grocery_add_sheet(&driver).await?;
        let unit_cap = driver
            .execute(
                "const unit = document.getElementById('grocery-unit');
                 return unit ? unit.autocapitalize : 'missing';",
                Vec::<serde_json::Value>::new(),
            )
            .await?
            .json()
            .as_str()
            .context("grocery unit autocapitalize not a string")?
            .to_string();
        // autocapitalize="off" reflects as "none" per the HTML spec.
        anyhow::ensure!(
            unit_cap == "off" || unit_cap == "none",
            "grocery unit autocapitalize is {unit_cap:?}"
        );
        Ok(())
    })()
    .await;
    let _ = driver.quit().await;
    result
}

/// Unsaved-changes guard: a dirty recipe editor asks before a tab tap
/// discards the form; Keep editing stays, Discard leaves and saves
/// nothing (feedback #14).
#[tokio::test(flavor = "multi_thread")]
async fn recipe_edit_discard_guard() -> anyhow::Result<()> {
    let addr = spawn_test_backend().await?;
    let base = format!("http://{addr}");
    let http = reqwest::Client::new();

    let status = http
        .post(format!("{base}/api/recipes"))
        .json(&RecipeInput {
            name: "Guarded Loaf".into(),
            sections: vec![],
            ingredients: vec![],
            instructions: vec![],
            instruction_sections: vec![],
            notes: String::new(),
            yield_amount: String::new(),
            source: String::new(),
        })
        .send()
        .await?
        .status();
    assert_eq!(status, 201);
    let recipes: Vec<Recipe> = http
        .get(format!("{base}/api/recipes"))
        .send()
        .await?
        .json()
        .await?;
    let id = recipes[0].id;

    wait_for_port(&webdriver_addr()).await?;
    let driver = open_headless_firefox().await?;
    let result = (|| async {
        driver.goto(format!("{base}/edit/{id}")).await?;
        wait_for_url_path(&driver, &format!("/edit/{id}")).await?;
        let name = driver.find(By::Id("recipe-name")).await?;
        name.send_keys(" (draft)").await?;

        // A clean editor navigates directly; a dirty one asks first.
        driver.find(By::Id("nav-grocery")).await?.click().await?;
        let dialog = driver.find(By::Id("editguard-dialog")).await;
        anyhow::ensure!(dialog.is_ok(), "dirty editor navigated without asking");
        driver.find(By::Id("editguard-keep")).await?.click().await?;
        wait_for_url_path(&driver, &format!("/edit/{id}")).await?;
        for _ in 0..25 {
            if driver.find(By::Id("editguard-dialog")).await.is_err() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        anyhow::ensure!(
            driver.find(By::Id("editguard-dialog")).await.is_err(),
            "dialog must close on Keep editing"
        );

        driver.find(By::Id("nav-grocery")).await?.click().await?;
        driver.find(By::Id("editguard-discard")).await?.click().await?;
        wait_for_url_path(&driver, "/grocery").await?;

        // Nothing was persisted by the discard.
        let saved: Vec<Recipe> = http
            .get(format!("{base}/api/recipes"))
            .send()
            .await?
            .json()
            .await?;
        anyhow::ensure!(
            saved.iter().any(|r| r.id == id && r.name == "Guarded Loaf"),
            "discard must not persist the draft: {:?}",
            saved.iter().map(|r| r.name.clone()).collect::<Vec<_>>()
        );

        // A clean editor still navigates without the dialog.
        driver.goto(format!("{base}/edit/{id}")).await?;
        wait_for_url_path(&driver, &format!("/edit/{id}")).await?;
        driver.find(By::Id("nav-recipes")).await?.click().await?;
        wait_for_url_path(&driver, "/").await?;
        anyhow::ensure!(
            driver.find(By::Id("editguard-dialog")).await.is_err(),
            "clean editor must navigate without asking"
        );
        Ok(())
    })()
    .await;
    let _ = driver.quit().await;
    result
}

/// Detail-view scale: multiplies displayed quantities, validates live and
/// resets; nothing is persisted.
#[tokio::test(flavor = "multi_thread")]
async fn scale_multiplies_quantities() -> anyhow::Result<()> {
    let addr = spawn_test_backend().await?;
    let base = format!("http://{addr}");
    let http = reqwest::Client::new();

    let status = http
        .post(format!("{base}/api/recipes"))
        .json(&RecipeInput {
            name: "Scalable".into(),
            sections: vec![],
            ingredients: vec![Ingredient {
                quantity: Some(200.0),
                unit: Some("g".into()),
                name: "Flour".into(),
                prep: None,
                section: None,
            }],
            instructions: vec![InstructionStep {
                text: "Mix the flour with water.".into(),
                section: None,
            }],
            instruction_sections: vec![],
            notes: String::new(),
            yield_amount: String::new(),
            source: String::new(),
        })
        .send()
        .await?
        .status();
    assert_eq!(status, 201);

    wait_for_port(&webdriver_addr()).await?;
    let driver = open_headless_firefox().await?;
    let result = (|| async {
        let recipes: Vec<Recipe> = http
            .get(format!("{base}/api/recipes"))
            .send()
            .await?
            .json()
            .await?;
        let id = recipes[0].id;
        driver.goto(format!("{base}/recipe/{id}")).await?;
        wait_for_url_path(&driver, &format!("/recipe/{id}")).await?;
        driver.find(By::Id("ingredient-list")).await?;
        let list = driver.find(By::Id("ingredient-list")).await?;
        let text = list.text().await?;
        anyhow::ensure!(text.contains("200 g Flour"), "unscaled text wrong: {text}");

        // Scale 2x -> 400 g.
        driver.find(By::Id("scale-input")).await?.send_keys("2").await?;
        tokio::time::sleep(Duration::from_millis(400)).await;
        let text = list.text().await?;
        anyhow::ensure!(
            text.contains("400 g Flour"),
            "scaled quantity missing (expected 400 g): {text}"
        );

        // An out-of-range scale shows the hint and does not scale.
        driver
            .find(By::Id("scale-input"))
            .await?
            .send_keys("000")
            .await?;
        tokio::time::sleep(Duration::from_millis(400)).await;
        driver
            .find(By::Css(".scale-hint"))
            .await
            .context("scale hint missing for an out-of-range scale")?;
        let text = list.text().await?;
        anyhow::ensure!(
            text.contains("200 g Flour"),
            "invalid scale must fall back to 1x: {text}"
        );

        // Reset returns to 1x.
        driver.find(By::Id("scale-reset")).await?.click().await?;
        tokio::time::sleep(Duration::from_millis(400)).await;
        let text = list.text().await?;
        anyhow::ensure!(
            text.contains("200 g Flour"),
            "reset did not restore 1x: {text}"
        );

        // The scale field is numbers-only, and focusing it selects the whole
        // value: typed letters replace the selection and are stripped (the
        // field ends up empty), and a digit typed afterwards lands alone.
        driver
            .find(By::Id("scale-input"))
            .await?
            .send_keys("abc")
            .await?;
        tokio::time::sleep(Duration::from_millis(300)).await;
        let value = driver
            .find(By::Id("scale-input"))
            .await?
            .prop("value")
            .await?
            .unwrap_or_default();
        anyhow::ensure!(
            value.is_empty(),
            "scale field must strip non-numeric input, got {value:?}"
        );
        driver
            .find(By::Id("scale-input"))
            .await?
            .send_keys("2")
            .await?;
        tokio::time::sleep(Duration::from_millis(300)).await;
        let value = driver
            .find(By::Id("scale-input"))
            .await?
            .prop("value")
            .await?
            .unwrap_or_default();
        anyhow::ensure!(
            value == "2",
            "a digit typed into the focused field must land alone, got {value:?}"
        );
        driver.find(By::Id("scale-reset")).await?.click().await?;

        // Tapping an ingredient line strikes it through; tapping again
        // clears it (session-only check-off).
        let line = driver
            .find(By::Css(".ingredient-item"))
            .await
            .context("ingredient line missing")?;
        line.click().await?;
        tokio::time::sleep(Duration::from_millis(300)).await;
        let crossed = driver
            .find(By::Css(".ingredient-item.crossed"))
            .await
            .is_ok();
        anyhow::ensure!(crossed, "tapping an ingredient must cross it out");
        driver.find(By::Css(".ingredient-item.crossed")).await?.click().await?;
        tokio::time::sleep(Duration::from_millis(300)).await;
        anyhow::ensure!(
            driver.find(By::Css(".ingredient-item.crossed")).await.is_err(),
            "second tap must clear the check-off"
        );

        // Steps: the number badge sits inline with the text (same top edge)
        // and tapping the step crosses it, tapping again clears it.
        let step = driver.find(By::Css(".instruction-item")).await?;
        let badge_top = step
            .find(By::Css(".step-badge"))
            .await?
            .rect()
            .await?
            .y;
        let text_top = step
            .find(By::Css(".step-text"))
            .await?
            .rect()
            .await?
            .y;
        anyhow::ensure!(
            (badge_top - text_top).abs() < 6.0,
            "step number must be inline with the text (badge {badge_top} vs text {text_top})"
        );
        step.click().await?;
        tokio::time::sleep(Duration::from_millis(300)).await;
        anyhow::ensure!(
            driver.find(By::Css(".instruction-item.crossed")).await.is_ok(),
            "tapping a step must cross it out"
        );
        driver
            .find(By::Css(".instruction-item.crossed"))
            .await?
            .click()
            .await?;
        tokio::time::sleep(Duration::from_millis(300)).await;
        anyhow::ensure!(
            driver.find(By::Css(".instruction-item.crossed")).await.is_err(),
            "second tap must clear the step check-off"
        );

        // The stored recipe is untouched by scaling.
        let detail = poll_detail_full(&http, &base, id).await?;
        anyhow::ensure!(
            detail.ingredients[0].quantity == Some(200.0),
            "scale must not be persisted into stored quantities"
        );
        Ok(())
    })()
    .await;
    let _ = driver.quit().await;
    result
}

/// Recipe → shopping list: the header cart button opens a bottom sheet with
/// one unchecked checkbox per ingredient, the All toggle selects everything,
/// unchecking one excludes just that line, Add pushes the selected lines as
/// separate grocery items with their base quantities (scale ignored), and
/// Cancel leaves the list untouched.
#[tokio::test(flavor = "multi_thread")]
async fn recipe_add_to_shopping_list_flow() -> anyhow::Result<()> {
    let addr = spawn_test_backend().await?;
    let base = format!("http://{addr}");
    let http = reqwest::Client::new();

    let status = http
        .post(format!("{base}/api/recipes"))
        .json(&RecipeInput {
            name: "Sheet Cake".into(),
            sections: vec![],
            ingredients: vec![
                Ingredient {
                    quantity: Some(200.0),
                    unit: Some("g".into()),
                    name: "Flour".into(),
                    prep: None,
                    section: None,
                },
                Ingredient {
                    quantity: Some(2.0),
                    unit: Some("tbsp".into()),
                    name: "Soy sauce".into(),
                    prep: Some("thinly sliced".into()),
                    section: None,
                },
                Ingredient {
                    quantity: None,
                    unit: None,
                    name: "Salt".into(),
                    prep: None,
                    section: None,
                },
            ],
            instructions: vec![],
            instruction_sections: vec![],
            notes: String::new(),
            yield_amount: String::new(),
            source: String::new(),
        })
        .send()
        .await?
        .status();
    assert_eq!(status, 201);

    wait_for_port(&webdriver_addr()).await?;
    let driver = open_headless_firefox().await?;
    let result = (|| async {
        let recipes: Vec<Recipe> = http
            .get(format!("{base}/api/recipes"))
            .send()
            .await?
            .json()
            .await?;
        let id = recipes[0].id;
        driver.goto(format!("{base}/recipe/{id}")).await?;
        wait_for_url_path(&driver, &format!("/recipe/{id}")).await?;
        driver.find(By::Id("ingredient-list")).await?;

        // Set a 2x scale first: the sheet must still offer base quantities.
        driver.find(By::Id("scale-input")).await?.send_keys("2").await?;
        tokio::time::sleep(Duration::from_millis(300)).await;

        // Open the sheet.
        driver.find(By::Id("hdr-cart")).await?.click().await?;
        let sheet = driver.find(By::Css(".sheet")).await.context("sheet missing")?;
        let rows = driver.find_all(By::Css(".sheet .sheet-row")).await?;
        anyhow::ensure!(rows.len() == 3, "expected 3 sheet rows, got {}", rows.len());
        let texts = sheet.text().await?;
        for expected in ["200 g Flour", "2 tbsp Soy sauce", "Salt"] {
            anyhow::ensure!(texts.contains(expected), "sheet missing '{expected}': {texts}");
        }
        anyhow::ensure!(
            !texts.contains("400 g Flour"),
            "sheet must show base quantities, not scaled: {texts}"
        );
        // Prep text is cooking information — it must not reach the list.
        anyhow::ensure!(
            !texts.contains("thinly sliced"),
            "sheet must not include prep text: {texts}"
        );
        for row in &rows {
            let checkbox = row.find(By::Css("input[type=checkbox]")).await?;
            anyhow::ensure!(
                !checkbox.is_selected().await?,
                "sheet lines must start unchecked"
            );
        }

        // Add is disabled while nothing is selected.
        let add = driver.find(By::Id("sheet-add")).await?;
        anyhow::ensure!(!add.is_enabled().await?, "Add must be disabled with no selection");

        // All selects everything, unchecking the flour excludes only it.
        driver.find(By::Id("sheet-all")).await?.click().await?;
        tokio::time::sleep(Duration::from_millis(200)).await;
        let rows = driver.find_all(By::Css(".sheet .sheet-row")).await?;
        rows[0].find(By::Css("input[type=checkbox]")).await?.click().await?;
        driver.find(By::Id("sheet-add")).await?.click().await?;
        wait_for_gone(&driver, ".sheet").await?;

        // Exactly the two selected lines landed on the list, in order.
        // Quantified lines are split: quantity/unit move out of the name.
        poll_grocery(&http, &base, "Soy sauce", None).await?;
        poll_grocery(&http, &base, "Salt", None).await?;
        let items: Vec<GroceryItem> = http
            .get(format!("{base}/api/grocery"))
            .send()
            .await?
            .json()
            .await?;
        let soy = items
            .iter()
            .find(|i| i.name == "Soy sauce")
            .context("split soy sauce item missing")?;
        anyhow::ensure!(
            soy.quantity == Some(2.0) && soy.unit == "tbsp",
            "cart push must split quantity/unit out of the line: {soy:?}"
        );
        let names: Vec<&str> = items.iter().map(|i| i.name.as_str()).collect();
        anyhow::ensure!(
            names == ["Soy sauce", "Salt"],
            "unexpected grocery contents: {names:?}"
        );
        anyhow::ensure!(
            driver.find(By::Css(".added-note")).await?.text().await?.contains("Added 2 items"),
            "confirmation note missing"
        );

        // Cancel leaves the list untouched, and the next open starts fresh.
        driver.find(By::Id("hdr-cart")).await?.click().await?;
        let rows = driver.find_all(By::Css(".sheet .sheet-row")).await?;
        anyhow::ensure!(rows.len() == 3, "sheet must reopen with all rows");
        for row in &rows {
            anyhow::ensure!(
                !row.find(By::Css("input[type=checkbox]")).await?.is_selected().await?,
                "reopened sheet must start unchecked again"
            );
        }
        driver.find(By::Id("sheet-cancel")).await?.click().await?;
        wait_for_gone(&driver, ".sheet").await?;
        let items: Vec<GroceryItem> = http
            .get(format!("{base}/api/grocery"))
            .send()
            .await?
            .json()
            .await?;
        anyhow::ensure!(items.len() == 2, "Cancel must not change the list");
        Ok(())
    })()
    .await;
    let _ = driver.quit().await;
    result
}

/// Grocery provenance + editing: adding a planned recipe's ingredients
/// stamps the provenance recipe on each line, the edit sheet shows the
/// recipe with its plan day ("… in 4 days"), renaming via the sheet updates
/// the list and the database, and checking the row's checkbox marks it
/// bought (removed).
#[tokio::test(flavor = "multi_thread")]
async fn grocery_edit_provenance_and_bought_flow() -> anyhow::Result<()> {
    let addr = spawn_test_backend().await?;
    let base = format!("http://{addr}");
    let http = reqwest::Client::new();

    // A recipe planned 4 days out, with two ingredients to push.
    let status = http
        .post(format!("{base}/api/recipes"))
        .json(&RecipeInput {
            name: "Provenance Loaf".into(),
            sections: vec![],
            ingredients: vec![
                Ingredient {
                    quantity: Some(120.0),
                    unit: Some("ml".into()),
                    name: "Lentils".into(),
                    prep: None,
                    section: None,
                },
                Ingredient {
                    quantity: Some(1.0),
                    unit: None,
                    name: "Onion".into(),
                    prep: None,
                    section: None,
                },
            ],
            instructions: vec![],
            instruction_sections: vec![],
            notes: String::new(),
            yield_amount: String::new(),
            source: String::new(),
        })
        .send()
        .await?
        .status();
    assert_eq!(status, 201);
    let recipes: Vec<Recipe> = http
        .get(format!("{base}/api/recipes"))
        .send()
        .await?
        .json()
        .await?;
    let recipe_id = recipes[0].id;

    let planned = (chrono::Local::now().date_naive() + chrono::Duration::days(4))
        .format("%Y-%m-%d");
    let status = http
        .post(format!("{base}/api/meal-plan"))
        .json(&serde_json::json!({ "date": planned.to_string(), "recipe_id": recipe_id }))
        .send()
        .await?
        .status();
    assert_eq!(status, 201);

    wait_for_port(&webdriver_addr()).await?;
    let driver = open_headless_firefox().await?;
    let result = (|| async {
        // Push the ingredients from the detail page's cart sheet.
        driver.goto(format!("{base}/recipe/{recipe_id}")).await?;
        wait_for_url_path(&driver, &format!("/recipe/{recipe_id}")).await?;
        driver.find(By::Id("ingredient-list")).await?;
        driver.find(By::Id("hdr-cart")).await?.click().await?;
        driver.find(By::Id("sheet-all")).await?.click().await?;
        driver.find(By::Id("sheet-add")).await?.click().await?;
        wait_for_gone(&driver, ".sheet").await?;

        driver.goto(format!("{base}/grocery")).await?;
        wait_for_url_path(&driver, "/grocery").await?;
        driver
            .find(By::XPath("//li[contains(@class, 'grocery-item') and contains(., '120 ml Lentils')]"))
            .await
            .context("recipe ingredient did not reach the grocery list")?;

        // Tap the row: the edit sheet opens with the provenance line.
        driver
            .find(By::XPath("//li[contains(@class, 'grocery-item') and contains(., '120 ml Lentils')]"))
            .await?
            .click()
            .await?;
        driver.find(By::Id("sheet-item-name")).await
            .context("edit sheet did not open")?;
        let source = driver.find(By::Id("sheet-item-source")).await?.text().await?;
        anyhow::ensure!(
            source == "Provenance Loaf in 4 days",
            "provenance line wrong: '{source}'"
        );

        // Rename and move to a named group. The group control must be the
        // emoji button grid (it went through datalist and dropdown before)
        // offering every preset category.
        let name_input = driver.find(By::Id("sheet-item-name")).await?;
        name_input.clear().await?;
        name_input.send_keys("Red lentils").await?;
        let buttons = driver
            .find_all(By::Css(".sheet-cats .cat-btn"))
            .await?;
        anyhow::ensure!(
            buttons.len() >= shared::GROCERY_CATEGORIES.len(),
            "expected the preset categories as buttons, got {}",
            buttons.len()
        );
        // The current group starts selected.
        driver
            .find(By::Css(".sheet-cats .cat-btn.selected .cat-name"))
            .await?
            .text()
            .await?;
        // Tap the Pantry button.
        driver.find(By::Id("cat-Pantry")).await?.click().await?;
        driver.find(By::Id("sheet-item-save")).await?.click().await?;
        wait_for_gone(&driver, ".sheet").await?;

        let texts = grocery_item_texts(&driver).await?;
        anyhow::ensure!(
            texts.iter().any(|t| t.contains("Red lentils")),
            "renamed item missing from the list: {texts:?}"
        );
        let items: Vec<serde_json::Value> = http
            .get(format!("{base}/api/grocery"))
            .send()
            .await?
            .json()
            .await?;
        let lentils = items
            .iter()
            .find(|i| i["name"] == "Red lentils")
            .context("rename never reached the database")?;
        anyhow::ensure!(
            lentils["category"] == "Pantry",
            "group change never reached the database: {items:?}"
        );

        // Checking the box marks the item bought: the row disappears.
        driver
            .find(By::XPath(
                "//li[contains(@class, 'grocery-item') and contains(., 'Red lentils')]//input[@type='checkbox']",
            ))
            .await?
            .click()
            .await?;
        poll_grocery_gone(&http, &base, "Red lentils").await?;
        let items: Vec<serde_json::Value> = http
            .get(format!("{base}/api/grocery"))
            .send()
            .await?
            .json()
            .await?;
        anyhow::ensure!(items.len() == 1, "only the lentils line should be gone: {items:?}");
        Ok(())
    })()
    .await;
    let _ = driver.quit().await;
    result
}

/// Recipes tab: live fuzzy search filters the grid, the sort menu orders it
/// (A–Z, then Random twice with fresh orders and a persisted choice), and
/// the detail header actions work — the meal-plan day chooser schedules the
/// recipe and Share surfaces the link.
#[tokio::test(flavor = "multi_thread")]
async fn recipes_search_sort_and_detail_actions_flow() -> anyhow::Result<()> {
    let addr = spawn_test_backend().await?;
    let base = format!("http://{addr}");
    let http = reqwest::Client::new();

    for (name, ingredient) in [
        ("Alpha Pancakes", "soy milk"),
        ("Beta Curry", "rice"),
        ("Gamma Soup", "soup greens"),
        ("Delta Loaf", "flour"),
        ("Epsilon Stew", "lentils"),
    ] {
        let payload = format!(
            r#"{{"name":"{name}","sections":[],"ingredients":[{{"quantity":1.0,"unit":"g","name":"{ingredient}","prep":null,"section":null}}],"instructions":[],"instruction_sections":[],"notes":"","yield":"","source":""}}"#
        );
        let status = http
            .post(format!("{base}/api/recipes"))
            .body(payload)
            .header("content-type", "application/json")
            .send()
            .await?
            .status();
        assert_eq!(status, 201);
    }

    wait_for_port(&webdriver_addr()).await?;
    let driver = open_headless_firefox().await?;
    let result = (|| async {
        driver.goto(format!("{base}/")).await?;
        wait_for_url_path(&driver, "/").await?;
        driver.find(By::Id("recipe-grid")).await?;

        let card_names = || async {
            let names = driver
                .find_all(By::Css(".recipe-card-name"))
                .await?;
            let mut texts = Vec::new();
            for name in &names {
                texts.push(name.text().await?);
            }
            Ok::<Vec<String>, anyhow::Error>(texts)
        };

        // -- Search: a typo'd query fuzzy-matches "Soup". --------------------
        driver.find(By::Id("fab-search")).await?.click().await?;
        let input = driver.find(By::Id("recipe-search")).await
            .context("search bar did not open")?;
        input.send_keys("soop").await?;
        tokio::time::sleep(Duration::from_millis(900)).await;
        let texts = card_names().await?;
        // Very lenient by design: Gamma Soup (typo'd name word) ranks first;
        // Alpha Pancakes trails via its "soy milk" ingredient (soy ≈ soop).
        // The unrelated recipes must stay out entirely.
        anyhow::ensure!(
            texts.first().context("search returned nothing")? == "Gamma Soup",
            "fuzzy search should rank Gamma Soup first: {texts:?}"
        );
        anyhow::ensure!(
            !texts.iter().any(|t| t.contains("Curry") || t.contains("Loaf") || t.contains("Stew")),
            "fuzzy search matched unrelated recipes: {texts:?}"
        );

        // Closing search restores the full grid.
        driver.find(By::Id("search-close")).await?.click().await?;
        tokio::time::sleep(Duration::from_millis(400)).await;
        anyhow::ensure!(card_names().await?.len() == 5, "closing search must restore the grid");

        // -- Sort: A–Z, then Random twice (fresh order, persisted). ----------
        driver.find(By::Id("fab-sort")).await?.click().await?;
        driver
            .find(By::Id("sort-name_asc"))
            .await
            .context("sort menu did not open")?
            .click()
            .await?;
        tokio::time::sleep(Duration::from_millis(300)).await;
        anyhow::ensure!(
            card_names().await?.first().context("empty grid")? == "Alpha Pancakes",
            "A–Z sort must put Alpha Pancakes first"
        );

        driver.find(By::Id("fab-sort")).await?.click().await?;
        driver.find(By::Id("sort-random")).await?.click().await?;
        tokio::time::sleep(Duration::from_millis(300)).await;
        let first_random = card_names().await?;
        driver.find(By::Id("fab-sort")).await?.click().await?;
        driver.find(By::Id("sort-random")).await?.click().await?;
        tokio::time::sleep(Duration::from_millis(300)).await;
        let second_random = card_names().await?;
        anyhow::ensure!(
            first_random != second_random,
            "two Random presses must reshuffle: {first_random:?} vs {second_random:?}"
        );
        let sort_setting: serde_json::Value = http
            .get(format!("{base}/api/settings/recipes_sort"))
            .send()
            .await?
            .json()
            .await?;
        anyhow::ensure!(
            sort_setting["value"] == "random",
            "sort choice must persist: {sort_setting:?}"
        );

        // -- Detail: day chooser adds the recipe to tomorrow. ----------------
        // Another recipe is already planned for today: the chooser must show
        // it (blaz-style thumbnails), and picking tomorrow schedules Alpha.
        let today = chrono::Local::now().date_naive().format("%Y-%m-%d").to_string();
        let recipes: Vec<serde_json::Value> = http
            .get(format!("{base}/api/recipes"))
            .send()
            .await?
            .json()
            .await?;
        let gamma = recipes
            .iter()
            .find(|r| r["name"] == "Gamma Soup")
            .context("Gamma Soup missing")?;
        let status = http
            .post(format!("{base}/api/meal-plan"))
            .json(&serde_json::json!({ "date": today, "recipe_id": gamma["id"] }))
            .send()
            .await?
            .status();
        assert_eq!(status, 201);

        driver
            .find(By::XPath(
                "//div[contains(@class, 'recipe-card-name') and contains(., 'Alpha Pancakes')]",
            ))
            .await?
            .click()
            .await?;
        wait_for_url_path_prefix(&driver, "/recipe/").await?;
        driver.find(By::Id("hdr-mealplan")).await?.click().await?;
        let sheet = driver.find(By::Css(".sheet")).await
            .context("day chooser did not open")?;
        let sheet_text = sheet.text().await?;
        anyhow::ensure!(
            sheet_text.contains("Assign \u{201c}Alpha Pancakes\u{201d} to"),
            "chooser must name the recipe: {sheet_text}"
        );
        let day_buttons = driver.find_all(By::Css(".sheet .day-btn")).await?;
        anyhow::ensure!(day_buttons.len() == 14, "expected 14 day buttons");
        anyhow::ensure!(
            day_buttons[0].text().await?.contains("Gamma Soup"),
            "today's row must show the planned recipe"
        );
        anyhow::ensure!(
            day_buttons[1].text().await?.contains("Nothing planned"),
            "tomorrow's row should start empty"
        );
        day_buttons[1].click().await?; // Tomorrow
        tokio::time::sleep(Duration::from_millis(800)).await;
        let tomorrow = (chrono::Local::now().date_naive() + chrono::Duration::days(1))
            .format("%Y-%m-%d")
            .to_string();
        let entries: Vec<serde_json::Value> = http
            .get(format!("{base}/api/meal-plan"))
            .send()
            .await?
            .json()
            .await?;
        anyhow::ensure!(
            entries.len() == 2,
            "expected the alpha entry alongside today's: {entries:?}"
        );
        anyhow::ensure!(
            entries
                .iter()
                .any(|e| e["date"] == tomorrow
                    && e["recipe"]["name"] == "Alpha Pancakes"),
            "meal-plan entry for tomorrow missing: {entries:?}"
        );

        // -- Share: surfaces the link note. ----------------------------------
        driver.find(By::Id("hdr-share")).await?.click().await?;
        let note = driver
            .find(By::Css(".added-note"))
            .await
            .context("share note missing")?
            .text()
            .await?;
        anyhow::ensure!(
            note.contains("copied") || note.contains("http"),
            "share note wrong: '{note}'"
        );
        Ok(())
    })()
    .await;
    let _ = driver.quit().await;
    result
}

/// Auth: recipe browsing stays public while the private tabs show the login
/// gate; a wrong password errors, the right one reveals the tab, and the
/// detail-page actions only exist for the authenticated.
#[tokio::test(flavor = "multi_thread")]
async fn auth_login_gate_flow() -> anyhow::Result<()> {
    let addr = spawn_test_backend_with_password(Some("fondue")).await?;
    let base = format!("http://{addr}");
    let http = reqwest::Client::new();

    // Anonymous API: grocery is gated, writes are gated…
    let status = http.get(format!("{base}/api/grocery")).send().await?.status();
    assert_eq!(status, 401);
    let status = http
        .post(format!("{base}/api/recipes"))
        .body(r#"{"name":"Gate Loaf","sections":[],"ingredients":[],"instructions":[],"instruction_sections":[],"notes":"","yield":"","source":""}"#)
        .header("content-type", "application/json")
        .send()
        .await?
        .status();
    assert_eq!(status, 401);

    // …but a logged-in cookie client can seed a recipe for browsing.
    let authed = reqwest::Client::builder().cookie_store(true).build()?;
    let status = authed
        .post(format!("{base}/api/login"))
        .json(&serde_json::json!({ "password": "fondue" }))
        .send()
        .await?
        .status();
    assert_eq!(status, 204);
    let status = authed
        .post(format!("{base}/api/recipes"))
        .json(&serde_json::json!({
            "name": "Gate Loaf",
            "sections": [],
            "ingredients": [{"quantity": 1.0, "unit": "g", "name": "flour", "prep": null, "section": null}],
            "instructions": [],
            "instruction_sections": [],
            "notes": "",
            "yield": "",
            "source": ""
        }))
        .send()
        .await?
        .status();
    assert_eq!(status, 201);

    wait_for_port(&webdriver_addr()).await?;
    let driver = open_headless_firefox().await?;
    let result = (|| async {
        // The recipes grid loads without any login.
        driver.goto(format!("{base}/")).await?;
        wait_for_url_path(&driver, "/").await?;
        driver
            .find(By::Css(".recipe-card-name"))
            .await
            .context("public grid did not render")?;

        // The Shopping tab is the login gate.
        driver.goto(format!("{base}/grocery")).await?;
        wait_for_url_path(&driver, "/grocery").await?;
        driver
            .find(By::Id("login-password"))
            .await
            .context("login gate missing on the shopping tab")?;

        // Wrong password errors.
        driver
            .find(By::Id("login-password"))
            .await?
            .send_keys("wrong")
            .await?;
        driver.find(By::Id("login-submit")).await?.click().await?;
        tokio::time::sleep(Duration::from_millis(600)).await;
        let error = driver
            .find(By::Css(".login-card .status-error"))
            .await?
            .text()
            .await?;
        anyhow::ensure!(error.contains("Wrong password"), "login error wrong: '{error}'");

        // The right password reveals the list.
        let input = driver.find(By::Id("login-password")).await?;
        input.clear().await?;
        input.send_keys("fondue").await?;
        driver.find(By::Id("login-submit")).await?.click().await?;
        tokio::time::sleep(Duration::from_millis(800)).await;
        driver
            .find(By::Id("grocery-fab-add"))
            .await
            .context("grocery content did not appear after login")?;

        // The detail page now shows the authenticated actions.
        driver.goto(format!("{base}/recipe/1")).await?;
        wait_for_url_path_prefix(&driver, "/recipe/").await?;
        driver.find(By::Id("ingredient-list")).await?;
        driver
            .find(By::Id("hdr-cart"))
            .await
            .context("detail actions missing after login")?;
        Ok(())
    })()
    .await;
    let _ = driver.quit().await;
    result
}

/// Poll until no element matches `selector` (e.g. a dialog has closed).
async fn wait_for_gone(driver: &WebDriver, selector: &str) -> anyhow::Result<()> {
    for _ in 0..50 {
        if driver.find_all(By::Css(selector)).await?.is_empty() {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    anyhow::bail!("'{selector}' never disappeared")
}

/// Shopping-list UX: the suggestions dropdown only opens for typed text while
/// the input is focused, "appel" fuzzy-matches the past entry "apple", the ×
/// button removes an item, and a removed item never comes back when another
/// one is added afterwards.
#[tokio::test(flavor = "multi_thread")]
/// Ticking an item off shows an undo bar; Undo re-adds it through the batch
/// endpoint so the category and the recipe provenance come back, and the
/// bar disappears once its expiry passes.
async fn grocery_bought_undo_restores_item_with_provenance() -> anyhow::Result<()> {
    let addr = spawn_test_backend().await?;
    let base = format!("http://{addr}");
    let http = reqwest::Client::new();

    wait_for_port(&addr.to_string()).await?;
    wait_for_port(&webdriver_addr()).await?;

    // Seed a recipe, then a grocery item with provenance + a fixed category
    // (explicit categories skip JEV, so undo must restore exactly it).
    let (status, body) = json_post(
        &http,
        &base,
        "/api/recipes",
        r#"{"name":"Undo Loaf","sections":[],"ingredients":[],"instructions":[],"instruction_sections":[],"notes":"","yield":"","source":""}"#,
    )
    .await?;
    anyhow::ensure!(status == 201, "recipe seed failed: {body}");
    let recipe_id = serde_json::from_str::<serde_json::Value>(&body)?["id"]
        .as_i64()
        .unwrap();
    let seeded = http
        .post(format!("{base}/api/grocery/batch"))
        .json(&serde_json::json!({
            "items": [{"name": "Oat Milk", "category": "Pantry"}],
            "recipe_id": recipe_id,
        }))
        .send()
        .await?;
    anyhow::ensure!(
        seeded.status().as_u16() == 201,
        "grocery seed failed: {}",
        seeded.status()
    );

    let driver = open_headless_firefox().await?;
    let result = (|| async {
        driver.goto(format!("{base}/grocery")).await?;
        wait_for_url_path(&driver, "/grocery").await?;

        let item_id = poll_first_grocery_id(&http, &base).await?;
        let row = driver.find(By::Id(format!("grocery-item-{item_id}"))).await?;
        row.find(By::Css("input[type=checkbox]")).await?.click().await?;

        // The undo bar appears; clicking Undo restores the item with its
        // category AND its recipe provenance.
        let mut bar = None;
        for _ in 0..25 {
            if let Ok(el) = driver.find(By::Css(".undo-toast .undo-text")).await {
                bar = Some(el);
                break;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        bar.context("undo bar did not appear after ticking an item")?;
        driver.find(By::Id("undo-restore")).await?.click().await?;
        let mut restored = None;
        for _ in 0..50 {
            let items: Vec<GroceryItem> = http
                .get(format!("{base}/api/grocery"))
                .send()
                .await?
                .json()
                .await?;
            if let Some(item) = items.iter().find(|i| i.name == "Oat Milk") {
                restored = Some(item.clone());
                break;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        let restored = restored.context("undo did not restore the item")?;
        anyhow::ensure!(
            restored.category == "Pantry",
            "undo must restore the category, got {:?}",
            restored.category
        );
        let provenance = restored
            .recipe
            .as_ref()
            .map(|r| r.id)
            .context("undo must restore the recipe provenance")?;
        anyhow::ensure!(
            provenance == recipe_id,
            "provenance points at recipe {provenance}, expected {recipe_id}"
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
        let bars = driver.find_all(By::Css(".undo-toast")).await?;
        anyhow::ensure!(
            bars.is_empty(),
            "undo bar must disappear after restoring"
        );

        // Expiry: a removal with no undo click fades the bar away.
        open_grocery_add_sheet(&driver).await?;
        let input = driver.find(By::Id("grocery-input")).await?;
        input.send_keys("Bread").await?;
        input.send_keys("\u{E007}").await?;
        poll_grocery(&http, &base, "Bread", None).await?;
        // The add already closed the dialog; the row clicks below must not
        // be blocked by a backdrop.
        wait_for_gone(&driver, ".add-dialog").await?;
        let items: Vec<GroceryItem> = http
            .get(format!("{base}/api/grocery"))
            .send()
            .await?
            .json()
            .await?;
        let bread_id = items
            .iter()
            .find(|i| i.name == "Bread")
            .map(|i| i.id)
            .context("Bread vanished before its checkbox click")?;
        let row = driver.find(By::Id(format!("grocery-item-{bread_id}"))).await?;
        row.find(By::Css("input[type=checkbox]")).await?.click().await?;
        let mut bar = None;
        for _ in 0..25 {
            if let Ok(el) = driver.find(By::Css(".undo-toast")).await {
                bar = Some(el);
                break;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        bar.context("undo bar missing for the second removal")?;
        tokio::time::sleep(Duration::from_millis(6800)).await;
        let bars = driver.find_all(By::Css(".undo-toast")).await?;
        anyhow::ensure!(
            bars.is_empty(),
            "undo bar must expire after ~6s without a click"
        );
        poll_grocery_gone(&http, &base, "Bread").await?;
        Ok(())
    })()
    .await;
    let _ = driver.quit().await;
    result
}

/// Feedback #2: the edit sheet's Delete button removes the item outright,
/// and the undo bar brings it back with its group intact.
#[tokio::test(flavor = "multi_thread")]
async fn grocery_edit_sheet_delete_flow() -> anyhow::Result<()> {
    let addr = spawn_test_backend().await?;
    let base = format!("http://{addr}");
    let http = reqwest::Client::new();

    wait_for_port(&addr.to_string()).await?;
    wait_for_port(&webdriver_addr()).await?;

    let seeded = http
        .post(format!("{base}/api/grocery"))
        .json(&serde_json::json!({"name": "Doomed Yogurt", "category": "Pantry"}))
        .send()
        .await?;
    anyhow::ensure!(
        seeded.status().as_u16() == 201,
        "grocery seed failed: {}",
        seeded.status()
    );

    let driver = open_headless_firefox().await?;
    let result = (|| async {
        driver.goto(format!("{base}/grocery")).await?;
        wait_for_url_path(&driver, "/grocery").await?;

        let item_id = poll_first_grocery_id(&http, &base).await?;
        // Tapping the row opens the edit sheet; Delete removes the item.
        let row = driver.find(By::Id(format!("grocery-item-{item_id}"))).await?;
        row.click().await?;
        driver.find(By::Id("sheet-item-delete")).await?.click().await?;

        let mut deleted = false;
        for _ in 0..25 {
            let items: Vec<GroceryItem> = http
                .get(format!("{base}/api/grocery"))
                .send()
                .await?
                .json()
                .await?;
            if items.iter().all(|i| i.name != "Doomed Yogurt") {
                deleted = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        anyhow::ensure!(deleted, "delete did not remove the item server-side");

        // Delete means delete: the name leaves the suggestion history too
        // (ticking off keeps it there by design).
        let mut scrubbed = false;
        for _ in 0..25 {
            let names: Vec<String> = http
                .get(format!("{base}/api/grocery/names"))
                .send()
                .await?
                .json()
                .await?;
            if !names.iter().any(|n| n.eq_ignore_ascii_case("doomed yogurt")) {
                scrubbed = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        anyhow::ensure!(scrubbed, "deleted name still in the suggestion history");

        // The undo bar appears; Undo restores the deleted item's group.
        let mut bar = None;
        for _ in 0..25 {
            if let Ok(el) = driver.find(By::Css(".undo-toast .undo-text")).await {
                bar = Some(el);
                break;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        bar.context("undo bar did not appear after deleting")?;
        driver.find(By::Id("undo-restore")).await?.click().await?;
        let mut restored = None;
        for _ in 0..50 {
            let items: Vec<GroceryItem> = http
                .get(format!("{base}/api/grocery"))
                .send()
                .await?
                .json()
                .await?;
            if let Some(item) = items.iter().find(|i| i.name == "Doomed Yogurt") {
                restored = Some(item.clone());
                break;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        let restored = restored.context("undo did not restore the deleted item")?;
        anyhow::ensure!(
            restored.category == "Pantry",
            "undo must restore the group, got {:?}",
            restored.category
        );
        // ...and restoring puts the name back into the suggestions.
        let mut suggested = false;
        for _ in 0..25 {
            let names: Vec<String> = http
                .get(format!("{base}/api/grocery/names"))
                .send()
                .await?
                .json()
                .await?;
            if names.iter().any(|n| n.eq_ignore_ascii_case("doomed yogurt")) {
                suggested = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        anyhow::ensure!(suggested, "restored name must be suggested again");
        Ok(())
    })()
    .await;
    let _ = driver.quit().await;
    result
}

/// Shopping-list notes (feedback #15): typed in the add sheet, shown inline
/// muted after the name, editable in the edit sheet, clearable with a blank.
#[tokio::test(flavor = "multi_thread")]
async fn grocery_notes_flow() -> anyhow::Result<()> {
    let addr = spawn_test_backend().await?;
    let base = format!("http://{addr}");
    let http = reqwest::Client::new();

    wait_for_port(&addr.to_string()).await?;
    wait_for_port(&webdriver_addr()).await?;
    let driver = open_headless_firefox().await?;
    let result = (|| async {
        driver.goto(format!("{base}/grocery")).await?;
        wait_for_url_path(&driver, "/grocery").await?;

        // Add with a note: the row reads "name, note".
        open_grocery_add_sheet(&driver).await?;
        driver.find(By::Id("grocery-input")).await?.send_keys("Oat milk").await?;
        driver.find(By::Id("grocery-note")).await?.send_keys("the soft one").await?;
        driver.find(By::Id("grocery-add")).await?.click().await?;
        let mut noted = String::new();
        for _ in 0..50 {
            if let Ok(row) = driver.find(By::Css(".grocery-item")).await {
                noted = row.text().await?;
                if noted.contains("Oat milk") && noted.contains("the soft one") {
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        anyhow::ensure!(
            noted.contains("Oat milk, the soft one"),
            "row must show the inline note, got {noted:?}"
        );

        // The note persisted and comes back from the API.
        poll_grocery(&http, &base, "Oat milk", None).await?;
        let items: Vec<serde_json::Value> = http
            .get(format!("{base}/api/grocery"))
            .send()
            .await?
            .json()
            .await?;
        let stored = items
            .iter()
            .find(|i| i["name"] == "Oat milk")
            .context("oat milk missing from the list")?;
        anyhow::ensure!(stored["note"] == "the soft one", "{stored:?}");

        // Edit: the sheet prefills the note; rewrite it.
        driver.find(By::Css(".grocery-item")).await?.click().await?;
        let mut note_field = None;
        for _ in 0..25 {
            if let Ok(el) = driver.find(By::Id("sheet-item-note")).await {
                note_field = Some(el);
                break;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        let note_field = note_field.context("edit sheet note field missing")?;
        let prefilled = driver
            .execute(
                "return document.getElementById('sheet-item-note').value;",
                Vec::<serde_json::Value>::new(),
            )
            .await?
            .json()
            .as_str()
            .context("note value not a string")?
            .to_string();
        anyhow::ensure!(
            prefilled == "the soft one",
            "edit sheet must prefill the note, got {prefilled:?}"
        );
        note_field.send_keys(" brand").await?;
        driver.find(By::Id("sheet-item-save")).await?.click().await?;
        let mut updated = String::new();
        for _ in 0..50 {
            if let Ok(row) = driver.find(By::Css(".grocery-item")).await {
                updated = row.text().await?;
                if updated.contains("brand") {
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        anyhow::ensure!(
            updated.contains("the soft one brand"),
            "edited note must render, got {updated:?}"
        );

        // Clear: blank note in the sheet, row shows plain name again.
        driver.find(By::Css(".grocery-item")).await?.click().await?;
        for _ in 0..25 {
            if driver.find(By::Id("sheet-item-note")).await.is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        // clear() and keyboard tricks are unreliable on the controlled
        // input — set the value and fire the input event directly (the
        // synthetic-event pattern the plan tests use).
        driver
            .execute(
                "const el = document.getElementById('sheet-item-note');
                 el.value = '';
                 el.dispatchEvent(new Event('input', {bubbles: true}));",
                Vec::<serde_json::Value>::new(),
            )
            .await?;
        driver.find(By::Id("sheet-item-save")).await?.click().await?;
        let mut plain = String::new();
        for _ in 0..50 {
            if let Ok(row) = driver.find(By::Css(".grocery-item")).await {
                plain = row.text().await?;
                if plain.contains("Oat milk") && !plain.contains("soft one") {
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        anyhow::ensure!(
            plain.contains("Oat milk") && !plain.contains("soft one"),
            "cleared note must vanish from the row, got {plain:?}"
        );
        Ok(())
    })()
    .await;
    let _ = driver.quit().await;
    result
}

/// Offline startup: with the server taken away, the app keeps the household
/// signed in (no login card anywhere), renders the cached lists on every
/// tab, opens previously visited recipe details, and shows the
/// No-connection bar.
#[tokio::test(flavor = "multi_thread")]
async fn offline_cached_startup_flow() -> anyhow::Result<()> {
    let (addr, shutdown) = spawn_test_backend_with_shutdown().await?;
    let base = format!("http://{addr}");
    let http = reqwest::Client::new();

    wait_for_port(&addr.to_string()).await?;
    wait_for_port(&webdriver_addr()).await?;

    // Seed one recipe with a grocery item pushed from it (provenance).
    let (status, body) = json_post(
        &http,
        &base,
        "/api/recipes",
        r#"{"name":"Offline Loaf","sections":[],"ingredients":[],"instructions":[],"instruction_sections":[],"notes":"","yield":"","source":""}"#,
    )
    .await?;
    anyhow::ensure!(status == 201, "recipe seed failed: {body}");
    let recipe_id = serde_json::from_str::<serde_json::Value>(&body)?["id"]
        .as_i64()
        .unwrap();
    let seeded = http
        .post(format!("{base}/api/grocery/batch"))
        .json(&serde_json::json!({
            "items": [{"name": "Offline Oats", "category": "Pantry"}],
            "recipe_id": recipe_id,
        }))
        .send()
        .await?;
    anyhow::ensure!(
        seeded.status().as_u16() == 201,
        "grocery seed failed: {}",
        seeded.status()
    );

    let driver = open_headless_firefox().await?;
    let result = (|| async {
        // Warm every cache while the server is up. Grocery also snapshots
        // the meal plan (provenance fetch) and the name history.
        driver.goto(format!("{base}/grocery")).await?;
        wait_for_url_path(&driver, "/grocery").await?;
        let item_id = poll_first_grocery_id(&http, &base).await?;
        let mut row = None;
        for _ in 0..25 {
            if let Ok(el) = driver.find(By::Id(format!("grocery-item-{item_id}"))).await {
                row = Some(el);
                break;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        row.context("grocery row did not render while online")?;

        // Recipes tab warms the grid snapshot; the detail visit warms the
        // write-through detail cache.
        let nav = driver
            .find(By::Id("nav-recipes"))
            .await?;
        nav.click().await?;
        let mut card = None;
        for _ in 0..25 {
            if let Ok(el) = driver.find(By::Css(".recipe-card")).await {
                card = Some(el);
                break;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        card.context("recipe card did not render while online")?;
        driver.goto(format!("{base}/recipe/{recipe_id}")).await?;
        wait_for_url_path(&driver, &format!("/recipe/{recipe_id}")).await?;
        let mut name_el = None;
        for _ in 0..25 {
            if let Ok(el) = driver.find(By::Css(".detail-name")).await {
                if !el.text().await?.trim().is_empty() {
                    name_el = Some(el);
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        name_el.context("detail did not render while online")?;

        // Take the server away. Everything from here runs against the
        // device's caches only.
        shutdown.send(true).ok();
        let mut down = false;
        for _ in 0..25 {
            if http
                .get(format!("{base}/api/version"))
                .send()
                .await
                .is_err()
            {
                down = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        anyhow::ensure!(down, "test server did not stop accepting");

        // Meal plan tab: fresh LoginGate must stay optimistic-authenticated
        // and the offline bar must appear.
        let nav = driver
            .find(By::Id("nav-plan"))
            .await?;
        nav.click().await?;
        let mut week_head = false;
        for _ in 0..40 {
            let head = driver.find(By::Css(".plan-week-head")).await.is_ok();
            let login = driver.find(By::Id("login-password")).await.is_ok();
            if head && !login {
                week_head = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        anyhow::ensure!(
            week_head,
            "meal plan must render offline without the login card"
        );
        let mut bar = false;
        for _ in 0..25 {
            if driver.find(By::Css(".offline-bar")).await.is_ok() {
                bar = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        anyhow::ensure!(bar, "offline bar missing while the server is down");

        // Grocery tab: the seeded row renders from the snapshot.
        let nav = driver
            .find(By::Id("nav-grocery"))
            .await?;
        nav.click().await?;
        let mut oats = false;
        for _ in 0..40 {
            if let Ok(list) = driver.find(By::Css(".grocery-item")).await {
                let text = list.text().await?;
                if text.contains("Offline Oats") {
                    oats = true;
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        anyhow::ensure!(oats, "grocery list must render offline from the cache");

        // Detail page: reach the recipe through the app itself. A goto
        // would ask the dead server for a fresh page load (which can never
        // complete), so the recipes tab renders from its snapshot and the
        // card's click pushes the client-side route; the detail then comes
        // from the visited-details cache.
        let nav = driver
            .find(By::Id("nav-recipes"))
            .await?;
        nav.click().await?;
        let mut card = None;
        for _ in 0..40 {
            if let Ok(el) = driver.find(By::Id(format!("recipe-card-{recipe_id}"))).await {
                card = Some(el);
                break;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        card.context("cached recipe card did not render offline")?
            .click()
            .await?;
        wait_for_url_path(&driver, &format!("/recipe/{recipe_id}")).await?;
        let mut name = String::new();
        for _ in 0..40 {
            if let Ok(el) = driver.find(By::Css(".detail-name")).await {
                name = el.text().await?;
                if !name.trim().is_empty() {
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        anyhow::ensure!(
            name.contains("Offline Loaf"),
            "visited recipe must render offline from the detail cache, got {name:?}"
        );
        Ok(())
    })()
    .await;
    let _ = driver.quit().await;
    result
}

async fn poll_first_grocery_id(http: &reqwest::Client, base: &str) -> anyhow::Result<i64> {
    for _ in 0..50 {
        let items: Vec<GroceryItem> = http
            .get(format!("{base}/api/grocery"))
            .send()
            .await?
            .json()
            .await?;
        if let Some(item) = items.first() {
            return Ok(item.id);
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    anyhow::bail!("no grocery item appeared")
}

/// Open the add-item sheet from the [+] FAB (the top add row is gone) and
/// wait for its name field.
async fn open_grocery_add_sheet(driver: &WebDriver) -> anyhow::Result<()> {
    driver.find(By::Id("grocery-fab-add")).await?.click().await?;
    for _ in 0..25 {
        if driver.find(By::Id("grocery-input")).await.is_ok() {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    anyhow::bail!("the add-item sheet did not open")
}

async fn json_post(
    http: &reqwest::Client,
    base: &str,
    path: &str,
    body: &str,
) -> anyhow::Result<(u16, String)> {
    let response = http
        .post(format!("{base}{path}"))
        .header("content-type", "application/json")
        .body(body.to_string())
        .send()
        .await?;
    let status = response.status().as_u16();
    let text = response.text().await?;
    Ok((status, text))
}

/// `GET {base}{path}`, returning the status and the raw body.
async fn json_get(
    http: &reqwest::Client,
    base: &str,
    path: &str,
) -> anyhow::Result<(u16, String)> {
    let response = http.get(format!("{base}{path}")).send().await?;
    let status = response.status().as_u16();
    let text = response.text().await?;
    Ok((status, text))
}

#[tokio::test(flavor = "multi_thread")]
async fn grocery_suggestions_removal_and_no_resurrection() -> anyhow::Result<()> {
    let addr = spawn_test_backend().await?;
    let base = format!("http://{addr}");
    let http = reqwest::Client::new();

    wait_for_port(&addr.to_string()).await?;
    wait_for_port(&webdriver_addr()).await?;
    let driver = open_headless_firefox().await?;
    let result = (|| async {
        driver.goto(format!("{base}/grocery")).await?;
        wait_for_url_path(&driver, "/grocery").await?;
        open_grocery_add_sheet(&driver)
            .await
            .context("grocery add sheet missing")?;

        // Empty input: the dropdown stays closed even while focused.
        driver.find(By::Id("grocery-input")).await?.click().await?;
        tokio::time::sleep(Duration::from_millis(300)).await;
        anyhow::ensure!(
            driver
                .find_all(By::Css(".suggestions .suggestion"))
                .await?
                .is_empty(),
            "dropdown must stay closed without typed text"
        );

        // The amount fields: a quantity of "2" + unit "packs" rides along
        // with the name on the next add. The add closes the dialog.
        driver.find(By::Id("grocery-qty")).await?.send_keys("2").await?;
        driver
            .find(By::Id("grocery-unit"))
            .await?
            .send_keys("packs")
            .await?;
        driver
            .find(By::Id("grocery-input"))
            .await?
            .send_keys("Oat milk")
            .await?;
        driver.find(By::Id("grocery-add")).await?.click().await?;
        wait_for_gone(&driver, ".add-dialog").await?;
        poll_grocery(&http, &base, "Oat milk", None).await?;
        let items: Vec<GroceryItem> = http
            .get(format!("{base}/api/grocery"))
            .send()
            .await?
            .json()
            .await?;
        let oat = items
            .iter()
            .find(|i| i.name == "Oat milk")
            .context("quantified item missing from the database")?;
        anyhow::ensure!(
            oat.quantity == Some(2.0) && oat.unit == "packs",
            "quantity/unit must be stored as typed: {oat:?}"
        );
        // The row renders the amount prefixed to the name.
        let row = driver
            .find(By::XPath(
                "//li[contains(@class, 'grocery-item') and contains(., 'Oat milk')]",
            ))
            .await
            .context("quantified row missing from the UI")?;
        anyhow::ensure!(
            row.text().await?.contains("2 packs"),
            "the row must show the amount prefix"
        );

        // Re-adding the same name + unit adds up: 2 + 3 = 5 packs, still one
        // row. The merged add answers with the existing row's id. Enter on
        // the input submits (the suggestion dropdown is open while the typed
        // text matches the existing row).
        open_grocery_add_sheet(&driver).await?;
        let qty = driver.find(By::Id("grocery-qty")).await?;
        qty.clear().await?;
        qty.send_keys("3").await?;
        // Every add resets the whole row, so the unit is typed again.
        let unit_field = driver.find(By::Id("grocery-unit")).await?;
        unit_field.clear().await?;
        unit_field.send_keys("packs").await?;
        let input = driver.find(By::Id("grocery-input")).await?;
        input.send_keys("Oat milk").await?;
        input.send_keys(Key::Enter).await?;
        wait_for_gone(&driver, ".add-dialog").await?;
        let mut merged = false;
        for _ in 0..25 {
            let items: Vec<GroceryItem> = http
                .get(format!("{base}/api/grocery"))
                .send()
                .await?
                .json()
                .await?;
            let oats: Vec<&GroceryItem> =
                items.iter().filter(|i| i.name == "Oat milk").collect();
            if oats.len() == 1 && oats[0].quantity == Some(5.0) {
                merged = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        anyhow::ensure!(merged, "same name+unit adds must add up to one row");
        let row_count = driver
            .find_all(By::XPath(
                "//li[contains(@class, 'grocery-item') and contains(., 'Oat milk')]",
            ))
            .await?
            .len();
        anyhow::ensure!(
            row_count == 1,
            "merged item must render as one row, got {row_count}"
        );

        // Add "apple" so there is a past entry to suggest. Every add resets
        // the row and closes the dialog, so this add is unquantified.
        open_grocery_add_sheet(&driver).await?;
        driver.find(By::Id("grocery-input")).await?.send_keys("apple").await?;
        driver.find(By::Id("grocery-add")).await?.click().await?;
        wait_for_gone(&driver, ".add-dialog").await?;
        driver
            .find(By::XPath("//li[contains(., 'apple')]"))
            .await
            .context("added item did not appear in the UI")?;
        poll_grocery(&http, &base, "apple", None).await?;
        // The dialog add resets quantity and unit: the manual apple must be
        // unquantified, or the suggestion tap below would merge into it.
        let items: Vec<GroceryItem> = http
            .get(format!("{base}/api/grocery"))
            .send()
            .await?
            .json()
            .await?;
        let apple = items
            .iter()
            .find(|i| i.name == "apple")
            .context("apple missing right after its add")?;
        anyhow::ensure!(
            apple.quantity.is_none() && apple.unit.is_empty(),
            "manual add must be unquantified: {apple:?}"
        );

        // Typing a fuzzy typo opens the dropdown with the close match.
        open_grocery_add_sheet(&driver).await?;
        let input = driver.find(By::Id("grocery-input")).await?;
        input.send_keys("appel").await?;
        let suggestion = driver
            .find(By::Css(".suggestions .suggestion"))
            .await
            .context("fuzzy suggestion for 'appel' did not appear");
        let suggestion = match suggestion {
            Ok(s) => s,
            Err(err) => {
                let src = driver.source().await.unwrap_or_default();
                anyhow::bail!("{err}; page source:\n{src}");
            }
        };
        suggestion.click().await?;
        // Tapping the suggestion adds into the same row (implicit 1 + 1 = 2)
        // and closes the dialog.
        wait_for_gone(&driver, ".add-dialog").await?;
        let mut merged = false;
        for _ in 0..50 {
            let items: Vec<GroceryItem> = http
                .get(format!("{base}/api/grocery"))
                .send()
                .await?
                .json()
                .await?;
            let rows: Vec<&GroceryItem> =
                items.iter().filter(|i| i.name == "apple").collect();
            if rows.len() == 1 && rows[0].quantity == Some(2.0) {
                merged = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        anyhow::ensure!(
            merged,
            "suggestion tap must merge into one apple row of 2"
        );

        // A second, different item in the same group.
        open_grocery_add_sheet(&driver).await?;
        driver.find(By::Id("grocery-input")).await?.send_keys("Milk").await?;
        driver.find(By::Id("grocery-add")).await?.click().await?;
        wait_for_gone(&driver, ".add-dialog").await?;
        poll_grocery(&http, &base, "Milk", None).await?;
        let texts = grocery_item_texts(&driver).await?;
        anyhow::ensure!(
            texts.iter().any(|t| t.contains("apple")) && texts.iter().any(|t| t.contains("Milk")),
            "expected 'apple' and 'Milk' rows, got {texts:?}"
        );

        // The dialog is already closed (every add closes it); the checkboxes
        // below must not be blocked by a backdrop.
        wait_for_gone(&driver, ".add-dialog").await?;

        // Checking the box (bought) removes every "apple" row from the UI
        // and the database.
        for _ in 0..10 {
            let apple_rows = driver
                .find_all(By::XPath(
                    "//li[contains(@class, 'grocery-item') and contains(., 'apple')]",
                ))
                .await?;
            if apple_rows.is_empty() {
                break;
            }
            apple_rows[0]
                .find(By::Css("input[type=checkbox]"))
                .await
                .context("bought checkbox missing on the item row")?
                .click()
                .await?;
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
        anyhow::ensure!(
            !grocery_item_texts(&driver).await?.iter().any(|t| t.contains("apple")),
            "removed item still visible in the UI"
        );
        poll_grocery_gone(&http, &base, "apple").await?;

        // Adding another item must NOT resurrect "apple".
        open_grocery_add_sheet(&driver).await?;
        let bread_input = driver.find(By::Id("grocery-input")).await?;
        bread_input.clear().await?;
        bread_input.send_keys("Bread").await?;
        driver.find(By::Id("grocery-add")).await?.click().await?;
        poll_grocery(&http, &base, "Bread", None).await?;
        tokio::time::sleep(Duration::from_millis(800)).await;
        let texts = grocery_item_texts(&driver).await?;
        anyhow::ensure!(
            !texts.iter().any(|t| t.contains("apple")),
            "'apple' came back after adding a new item: {texts:?}"
        );
        let grocery: Vec<GroceryItem> = http
            .get(format!("{base}/api/grocery"))
            .send()
            .await?
            .json()
            .await?;
        anyhow::ensure!(
            !grocery.iter().any(|i| i.name == "apple"),
            "'apple' back in the database: {grocery:?}"
        );
        Ok(())
    })()
    .await;
    let _ = driver.quit().await;
    result
}

/// Import-from-URL: the browser flow fetches a local recipe page through the
/// backend importer, shows the preview in the editor, and saving goes through
/// the normal API. (The backend in this suite allows loopback targets so the
/// fixture page below can be fetched.)
#[tokio::test(flavor = "multi_thread")]
async fn import_from_url_flow() -> anyhow::Result<()> {
    let addr = spawn_test_backend().await?;
    let base = format!("http://{addr}");
    let http = reqwest::Client::new();

    // A tiny recipe page (JSON-LD) served on loopback by the test itself.
    let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    let fixture_addr = listener.local_addr()?;
    let fixture = r#"
<!DOCTYPE html>
<html><head><title>Breton Galette — Fixture</title>
<script type="application/ld+json">
{"@type":"Recipe","name":"Breton Galette Complète",
 "description":"A complete buckwheat galette.",
 "recipeYield":"2 galettes",
 "recipeIngredient":["2 buckwheat galettes","2 eggs","60 g gruyère, grated"],
 "recipeInstructions":[
   {"@type":"HowToStep","text":"Warm the galettes."},
   {"@type":"HowToStep","text":"Crack an egg onto each."},
   {"@type":"HowToStep","text":"Season.<br><strong>Chef's Notes:</strong> Rest before serving."},
   {"@type":"HowToStep","text":"Add cheese, fold and serve."}]}
</script></head>
<body><h1>Breton Galette Complète</h1></body></html>
"#;
    std::thread::spawn(move || {
        use std::io::{Read, Write};
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            let mut buffer = [0u8; 4096];
            let _ = stream.read(&mut buffer);
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                fixture.len(),
                fixture
            );
            let _ = stream.write_all(response.as_bytes());
        }
    });

    // API-level: the endpoint returns a preview; nothing is persisted.
    let status = http
        .post(format!("{base}/api/recipes/import"))
        .json(&serde_json::json!({ "url": format!("http://{fixture_addr}/galette") }))
        .send()
        .await?
        .status();
    assert_eq!(status, 200, "import endpoint must return a preview");
    let recipes: Vec<Recipe> = http
        .get(format!("{base}/api/recipes"))
        .send()
        .await?
        .json()
        .await?;
    anyhow::ensure!(
        recipes.is_empty(),
        "import must not create rows: {recipes:?}"
    );

    // Browser flow: FAB → /import → URL → preview in the editor → save.
    wait_for_port(&webdriver_addr()).await?;
    let driver = open_headless_firefox().await?;
    let result = (|| async {
        driver.goto(format!("{base}/")).await?;
        driver.find(By::Id("fab-add-recipe")).await?.click().await?;
        driver
            .find(By::Id("fab-menu-import-url"))
            .await
            .context("+ menu did not open")?
            .click()
            .await?;
        wait_for_url_path(&driver, "/import").await?;
        driver
            .find(By::Id("import-url"))
            .await?
            .send_keys(format!("http://{fixture_addr}/galette"))
            .await?;
        driver.find(By::Id("import-fetch")).await?.click().await?;

        // The preview summary shows no method pill (removed) and the editor
        // is prefilled with the imported data.
        let summary = driver
            .find(By::Id("import-summary"))
            .await
            .context("import summary did not appear")?;
        let summary_text = summary.text().await?;
        anyhow::ensure!(
            !summary_text.contains("json_ld"),
            "method pill should be gone from the summary: {summary_text}"
        );

        // The prefilled editor carries the imported name and ingredients.
        let name_value = driver
            .find(By::Id("recipe-name"))
            .await?
            .value()
            .await?
            .unwrap_or_default();
        anyhow::ensure!(
            name_value == "Breton Galette Complète",
            "editor should be prefilled with the imported name, got '{name_value}'"
        );
        let rows = ingredient_row_texts(&driver).await?;
        anyhow::ensure!(
            rows.iter().any(|t| t.contains("gruyère")),
            "imported ingredients missing from the editor: {rows:?}"
        );

        // Saving goes through the normal create endpoint.
        click_scrolled(&driver, "recipe-submit").await?;
        wait_for_url_path_prefix(&driver, "/recipe/").await?;
        let detail_url = driver.current_url().await?;
        let id: i64 = detail_url
            .path()
            .rsplit('/')
            .next()
            .and_then(|s| s.parse().ok())
            .context("detail url does not contain a recipe id")?;

        let name_heading = driver.find(By::Css(".detail-name")).await?;
        let shown = name_heading.text().await?;
        anyhow::ensure!(
            shown == "Breton Galette Complète",
            "detail shows '{shown}', expected 'Breton Galette Complète'"
        );
        driver.find(By::Id("hdr-edit")).await?;
        driver.find(By::Id("hdr-delete")).await?;
        let ingredients = driver
            .find(By::Id("ingredient-list"))
            .await?
            .text()
            .await?;
        // Prep notes render as their own muted line under the name, so the
        // quantity+name and the prep word are separate expectations here.
        for expected in ["2 buckwheat galettes", "2 eggs", "60 g gruyère", "grated"] {
            anyhow::ensure!(
                ingredients.contains(expected),
                "imported ingredient '{expected}' missing from detail: {ingredients}"
            );
        }
        let instructions = driver
            .find(By::Id("instruction-list"))
            .await?
            .text()
            .await?;
        anyhow::ensure!(
            instructions.contains("Crack an egg onto each."),
            "imported instruction missing from detail: {instructions}"
        );
        // The tagged fixture step must arrive as clean prose: no HTML tags
        // and the decoded apostrophe from "Chef's".
        anyhow::ensure!(
            instructions.contains("Season. Chef's Notes: Rest before serving."),
            "tagged instruction not sanitized: {instructions}"
        );
        anyhow::ensure!(
            !instructions.contains('<'),
            "HTML tags leaked into detail instructions: {instructions}"
        );
        let source_text = driver.find(By::Id("detail-source")).await?.text().await?;
        anyhow::ensure!(
            source_text.contains("galette"),
            "source URL not shown on the detail page: {source_text}"
        );

        let detail = poll_detail_full(&http, &base, id).await?;
        anyhow::ensure!(
            detail.source == format!("http://{fixture_addr}/galette"),
            "imported source URL must be preserved, got '{}'",
            detail.source
        );
        anyhow::ensure!(
            detail.ingredients.len() == 3 && detail.yield_amount == "2 galettes",
            "imported structure incomplete: {detail:?}"
        );
        Ok(())
    })()
    .await;
    let _ = driver.quit().await;
    result
}

/// Vision-endpoint mock: records every request body into `log` (the test
/// asserts the photo arrived as a base64 data URI) and answers each request
/// with `answer` — an OpenRouter chat-completions response.
fn vision_mock_server(log: std::sync::Arc<std::sync::Mutex<String>>, answer: String) -> SocketAddr {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            // Read until the promised Content-Length has fully arrived (the
            // base64 image makes the JSON body exceed one read).
            use std::io::Read;
            let mut buffer: Vec<u8> = Vec::new();
            let mut chunk = [0u8; 16384];
            loop {
                let Ok(n) = stream.read(&mut chunk) else { break };
                if n == 0 {
                    break;
                }
                buffer.extend_from_slice(&chunk[..n]);
                if let Some(header_end) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
                    let headers = String::from_utf8_lossy(&buffer[..header_end]);
                    let length: usize = headers
                        .lines()
                        .find_map(|line| {
                            let (name, value) = line.split_once(':')?;
                            name.eq_ignore_ascii_case("content-length")
                                .then(|| value.trim().parse().ok())?
                        })
                        .unwrap_or(0);
                    if buffer.len() >= header_end + 4 + length {
                        break;
                    }
                }
            }
            if let Ok(mut log) = log.lock() {
                log.push_str(&String::from_utf8_lossy(&buffer));
            }
            use std::io::Write;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                answer.len(),
                answer
            );
            let _ = stream.write_all(response.as_bytes());
        }
    });
    addr
}

/// Import from image: the vision endpoint is a local mock answering a canned
/// recipe. The browser picks a PNG, the preview fills the editor, saving
/// stores the recipe WITH the picked photo as its image.
#[tokio::test(flavor = "multi_thread")]
async fn import_from_image_flow() -> anyhow::Result<()> {
    let log: std::sync::Arc<std::sync::Mutex<String>> = Default::default();
    let content = serde_json::json!({
        "name": "Photo Pancakes",
        "sections": [],
        "ingredients": [
            {"quantity": 200, "unit": "g", "name": "flour", "prep": null, "section": null},
            {"quantity": 1, "unit": "tsp", "name": "baking powder", "prep": null, "section": null}
        ],
        "instructions": [
            {"text": "Whisk everything.", "section": null},
            {"text": "Fry until golden.", "section": null}
        ],
        "instruction_sections": [],
        "notes": "",
        "yield": "4 pancakes"
    })
    .to_string();
    let answer = serde_json::json!({"choices": [{"message": {"content": content}}]}).to_string();
    let vision_addr = vision_mock_server(log.clone(), answer);

    // The backend is pointed at the mock like the production config points
    // at OpenRouter.
    let addr = spawn_test_backend_with_vision(format!(
        "http://{vision_addr}/v1/chat/completions"
    ))
    .await?;
    let base = format!("http://{addr}");
    let http = reqwest::Client::new();

    // A small valid PNG on disk, selectable by the browser.
    let png_path = std::env::temp_dir().join("bouedig-e2e-import.png");
    std::fs::write(&png_path, tiny_png()).context("failed to write test photo")?;

    wait_for_port(&addr.to_string()).await?;
    wait_for_port(&webdriver_addr()).await?;
    let driver = open_headless_firefox().await?;
    let result = (|| async {
        driver.goto(format!("{base}/")).await?;
        driver.find(By::Id("fab-add-recipe")).await?.click().await?;
        driver
            .find(By::Id("fab-menu-import-image"))
            .await?
            .click()
            .await?;
        wait_for_url_path(&driver, "/import-image").await?;
        driver
            .find(By::Id("import-image"))
            .await?
            .send_keys(png_path.to_str().unwrap())
            .await?;
        driver.find(By::Id("import-image-submit")).await?.click().await?;

        // The preview fills the editor with the mock's recipe.
        let mut name_input = None;
        for _ in 0..25 {
            if let Ok(el) = driver.find(By::Id("recipe-name")).await {
                name_input = Some(el);
                break;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        let name_input = name_input.context("editor did not open after image import")?;
        let name = name_input.prop("value").await?.unwrap_or_default();
        anyhow::ensure!(
            name == "Photo Pancakes",
            "editor should carry the extracted name, got {name:?}"
        );
        driver.find(By::Id("import-summary")).await?;
        // The mock received the photo as a base64 data URI.
        anyhow::ensure!(
            log.lock().unwrap().contains("data:image/png;base64,"),
            "the vision call did not carry the photo"
        );

        // Save: the editor posts the recipe WITH the picked photo.
        click_scrolled(&driver, "recipe-submit").await?;
        wait_for_url_path_prefix(&driver, "/recipe/").await?;
        let url = driver.current_url().await?;
        let id: i64 = url
            .path()
            .rsplit('/')
            .next()
            .and_then(|s| s.parse().ok())
            .context("detail url does not contain a recipe id")?;
        let detail: serde_json::Value = http
            .get(format!("{base}/api/recipes/{id}"))
            .send()
            .await?
            .json()
            .await?;
        anyhow::ensure!(
            detail["name"] == "Photo Pancakes",
            "saved recipe wrong: {detail}"
        );
        // The import photo is NOT used as the recipe image (user decision) —
        // the recipe saves without one.
        anyhow::ensure!(
            detail["image"].as_str().is_none(),
            "import photo must not become the recipe image: {detail}"
        );
        let ingredients = detail["ingredients"]
            .as_array()
            .context("no ingredients")?;
        anyhow::ensure!(
            ingredients.len() == 2 && ingredients[0]["name"] == "flour",
            "extracted ingredients wrong: {ingredients:?}"
        );
        Ok(())
    })()
    .await;
    let _ = driver.quit().await;
    result
}

/// Opening the meal plan centers today's day section in the viewport —
/// the week pager starts on Saturday, and mid-week meals would otherwise
/// sit below the fold (feedback #16).
#[tokio::test(flavor = "multi_thread")]
async fn meal_plan_centers_today_on_open() -> anyhow::Result<()> {
    let addr = spawn_test_backend().await?;
    let base = format!("http://{addr}");
    let http = reqwest::Client::new();

    let status = http
        .post(format!("{base}/api/recipes"))
        .json(&RecipeInput {
            name: "Centered Soup".into(),
            sections: vec![],
            ingredients: vec![],
            instructions: vec![],
            instruction_sections: vec![],
            notes: String::new(),
            yield_amount: String::new(),
            source: String::new(),
        })
        .send()
        .await?
        .status();
    assert_eq!(status, 201);
    let recipes: Vec<Recipe> = http
        .get(format!("{base}/api/recipes"))
        .send()
        .await?
        .json()
        .await?;
    let recipe_id = recipes[0].id;
    let today = chrono::Local::now().date_naive().to_string();
    let status = http
        .post(format!("{base}/api/meal-plan"))
        .json(&serde_json::json!({ "date": today, "recipe_id": recipe_id }))
        .send()
        .await?
        .status();
    assert_eq!(status, 201);

    wait_for_port(&webdriver_addr()).await?;
    let driver = open_headless_firefox().await?;
    let result = (|| async {
        driver.goto(format!("{base}/meal-plan")).await?;
        wait_for_url_path(&driver, "/meal-plan").await?;
        wait_for_plan_render(&driver).await?;

        // Give the centering effect its beat, then measure where today's
        // section sits. Its middle must land in the middle band of the
        // viewport — never mind exact pixels.
        tokio::time::sleep(Duration::from_millis(600)).await;
        let off_center = driver
            .execute(
                &format!(
                    "const el = document.getElementById('plan-day-{today}');
                     if (!el) return -1;
                     const rect = el.getBoundingClientRect();
                     return Math.abs((rect.top + rect.height / 2) - (window.innerHeight / 2));"
                ),
                Vec::<serde_json::Value>::new(),
            )
            .await?
            .json()
            .as_f64()
            .context("off-center distance not a number")?;
        anyhow::ensure!(
            off_center >= 0.0 && off_center < window_center_tolerance(),
            "today's section must open near the viewport center, off by {off_center}px"
        );
        Ok(())
    })()
    .await;
    let _ = driver.quit().await;
    result
}

fn window_center_tolerance() -> f64 {
    // Sections are tall; half a viewport either way still reads as
    // "centered" for the household's purpose.
    300.0
}

/// Meal plan: add a recipe to a day through the picker, see the card, then
/// remove it again.
#[tokio::test(flavor = "multi_thread")]
async fn meal_plan_add_and_remove_flow() -> anyhow::Result<()> {
    let addr = spawn_test_backend().await?;
    let base = format!("http://{addr}");
    let http = reqwest::Client::new();

    // Seed two recipes directly through the API.
    for name in ["Plan Soup", "Plan Pasta"] {
        let status = http
            .post(format!("{base}/api/recipes"))
            .json(&RecipeInput {
                name: name.into(),
                sections: vec![],
                ingredients: vec![],
                instructions: vec![InstructionStep { text: "Cook.".into(), section: None }],
                instruction_sections: vec![],
                notes: String::new(),
                yield_amount: String::new(),
                source: String::new(),
            })
            .send()
            .await?
            .status();
        assert_eq!(status, 201);
    }

    wait_for_port(&addr.to_string()).await?;
    wait_for_port(&webdriver_addr()).await?;
    let driver = open_headless_firefox().await?;
    let result = (|| async {
        driver.goto(format!("{base}/meal-plan")).await?;
        wait_for_url_path(&driver, "/meal-plan").await?;

        // The week pager renders exactly seven day sections (Sat→Fri).
        // The wasm client needs a moment to boot, so poll for the first
        // render.
        let mut day_count: i64 = 0;
        for _ in 0..50 {
            day_count = driver
                .execute(
                    "return document.querySelectorAll('.plan-day').length;",
                    Vec::<serde_json::Value>::new(),
                )
                .await?
                .json()
                .as_i64()
                .context("day count not a number")?;
            if day_count > 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        anyhow::ensure!(
            day_count == 7,
            "expected 7 day sections in the week pager, got {day_count}"
        );

        // Smart default: on Friday evening the tab opens on next week
        // (planning time); otherwise on the current week. The Today button
        // only renders when the app is NOT on the current week, so its
        // presence is the signal — press it to normalize. (Reading the
        // title text here races the wasm render and can come back empty.)
        if driver.find(By::Id("plan-week-today")).await.is_ok() {
            driver
                .find(By::Id("plan-week-today"))
                .await?
                .click()
                .await?;
            tokio::time::sleep(Duration::from_millis(400)).await;
        }
        let title_text = week_title_text(&driver).await?;
        anyhow::ensure!(
            title_text == "This week",
            "the Today button must return to the current week, got {title_text}"
        );

        // The current week runs Saturday→Friday and contains today. On
        // Saturdays the first day IS today, so its label renders as
        // "Today" instead of "Sat, …".
        let first_label = driver
            .execute(
                "return document.querySelector('.plan-day-label').textContent;",
                Vec::<serde_json::Value>::new(),
            )
            .await?
            .json()
            .as_str()
            .context("first label missing")?
            .to_string();
        anyhow::ensure!(
            first_label.starts_with("Sat, ") || first_label == "Today",
            "the week must start on Saturday, got {first_label:?}"
        );
        driver
            .find(By::XPath(
                "//div[contains(@class, 'plan-day')][.//span[@class='plan-day-label' and text()='Today']]",
            ))
            .await
            .context("the current week must contain today")?;

        // Arrows flip weeks: next shifts every date by seven days, prev
        // comes back to the identical week.
        let first_id_script = "return document.querySelector('.plan-day').id;";
        let before = driver
            .execute(first_id_script, Vec::<serde_json::Value>::new())
            .await?
            .json()
            .as_str()
            .context("first day id missing")?
            .to_string();
        driver
            .find(By::Id("plan-week-next"))
            .await?
            .click()
            .await?;
        tokio::time::sleep(Duration::from_millis(400)).await;
        let title_text = week_title_text(&driver).await?;
        anyhow::ensure!(
            title_text == "Next week",
            "the next arrow must move to next week, got {title_text}"
        );
        let after = driver
            .execute(first_id_script, Vec::<serde_json::Value>::new())
            .await?
            .json()
            .as_str()
            .context("first day id missing")?
            .to_string();
        anyhow::ensure!(
            before != after,
            "next week must shift the rendered days: {before} -> {after}"
        );
        driver
            .find(By::Id("plan-week-prev"))
            .await?
            .click()
            .await?;
        tokio::time::sleep(Duration::from_millis(400)).await;
        let restored = driver
            .execute(first_id_script, Vec::<serde_json::Value>::new())
            .await?
            .json()
            .as_str()
            .context("first day id missing")?
            .to_string();
        anyhow::ensure!(
            restored == before,
            "the previous arrow must restore the original week"
        );

        // Every rendered day must be unique — duplicated sections were the
        // symptom of broken negative date math in the old range code.
        let unique_labels = driver
            .execute(
                "return Array.from(document.querySelectorAll('.plan-day-label')).filter(l => l.textContent !== 'Today' && l.textContent !== 'Tomorrow').length;",
                Vec::<serde_json::Value>::new(),
            )
            .await?
            .json()
            .as_i64()
            .context("label count missing")?;
        let unique_days = driver
            .execute(
                "var texts = Array.from(document.querySelectorAll('.plan-day-label')).filter(l => l.textContent !== 'Today' && l.textContent !== 'Tomorrow').map(l => l.textContent); return new Set(texts).size;",
                Vec::<serde_json::Value>::new(),
            )
            .await?
            .json()
            .as_i64()
            .context("unique label count missing")?;
        anyhow::ensure!(
            unique_days == unique_labels,
            "duplicate day sections rendered: {unique_days} unique of {unique_labels}"
        );

        // Today's section: open its picker via the labeled section.
        driver
            .find(By::XPath(
                "//div[contains(@class, 'plan-day')][.//span[@class='plan-day-label' and text()='Today']]//button[@class='plan-add']",
            ))
            .await?
            .click()
            .await?;
        driver
            .find(By::Id("plan-search"))
            .await
            .context("picker dialog did not open")?;

        // Search filters the picker rows; pick the soup.
        driver
            .find(By::Id("plan-search"))
            .await?
            .send_keys("Plan Soup")
            .await?;
        let row = driver
            .find(By::XPath(
                "//button[contains(@class, 'plan-picker-row') and contains(., 'Plan Soup')]",
            ))
            .await?;
        row.click().await?;
        tokio::time::sleep(Duration::from_millis(800)).await;

        // The card appears in today's section.
        let card = driver
            .find(By::XPath(
                "//div[contains(@class, 'plan-card') and contains(., 'Plan Soup')]",
            ))
            .await
            .context("planned card did not appear")?;
        let _ = card;

        // The database has the entry for today.
        let entries: Vec<serde_json::Value> = http
            .get(format!("{base}/api/meal-plan"))
            .send()
            .await?
            .json()
            .await?;
        anyhow::ensure!(
            entries.len() == 1,
            "expected 1 meal plan entry, got {entries:?}"
        );

        // Remove it via the card's × button.
        driver
            .find(By::Css(".plan-card .plan-remove"))
            .await?
            .click()
            .await?;
        tokio::time::sleep(Duration::from_millis(800)).await;
        let entries: Vec<serde_json::Value> = http
            .get(format!("{base}/api/meal-plan"))
            .send()
            .await?
            .json()
            .await?;
        anyhow::ensure!(
            entries.is_empty(),
            "meal plan entry must be gone: {entries:?}"
        );
        Ok(())
    })()
    .await;
    let _ = driver.quit().await;
    result
}

// ---------------------------------------------------------------------------
// Shared UI assertions & helpers
// ---------------------------------------------------------------------------

/// Scroll a form element into view before clicking it (fixed bottom nav
/// otherwise intercepts clicks near the viewport bottom).
async fn click_scrolled(driver: &WebDriver, id: &str) -> anyhow::Result<()> {
    driver
        .execute(
            format!(
                "var el = document.getElementById('{id}'); if (el) el.scrollIntoView({{block: 'center'}});"
            ),
            Vec::<serde_json::Value>::new(),
        )
        .await?;
    driver.find(By::Id(id)).await?.click().await?;
    Ok(())
}

/// Open the ingredient modal, fill it and save. Empty qty/unit/prep are
/// skipped so the recipe can have unquantified ingredients.
async fn add_ingredient_modal(
    driver: &WebDriver,
    qty: &str,
    unit: &str,
    name: &str,
    prep: &str,
) -> anyhow::Result<()> {
    click_scrolled(driver, "add-ingredient").await?;
    let modal = driver
        .find(By::Id("modal-name"))
        .await
        .context("ingredient modal did not open")?;
    if !qty.is_empty() {
        driver.find(By::Id("modal-qty")).await?.send_keys(qty).await?;
    }
    if !unit.is_empty() {
        driver.find(By::Id("modal-unit")).await?.send_keys(unit).await?;
    }
    modal.send_keys(name).await?;
    if !prep.is_empty() {
        driver.find(By::Id("modal-prep")).await?.send_keys(prep).await?;
    }
    click_scrolled(driver, "modal-save").await?;
    Ok(())
}

/// Open the instruction modal, fill it and save.
async fn add_step_modal(
    driver: &WebDriver,
    text: &str,
    section: Option<&str>,
) -> anyhow::Result<()> {
    click_scrolled(driver, "add-step").await?;
    if let Some(section) = section {
        // The section picker is a button row; tap the named section (retry:
        // the row renders a beat after the modal opens).
        let mut button = None;
        let xpath = format!(
            "//div[contains(@class, 'section-options')]//button[normalize-space()='{}']",
            section
        );
        for _ in 0..25 {
            if let Ok(el) = driver.find(By::XPath(&xpath)).await {
                button = Some(el);
                break;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        button
            .with_context(|| format!("section button '{section}' never appeared"))?
            .click()
            .await?;
    }
    driver
        .find(By::Id("modal-step-text"))
        .await
        .context("instruction modal did not open")?
        .send_keys(text)
        .await?;
    click_scrolled(driver, "modal-save").await?;
    Ok(())
}

/// Create a new instruction section via its modal.
async fn add_step_section_modal(driver: &WebDriver, name: &str) -> anyhow::Result<()> {
    click_scrolled(driver, "add-step-section").await?;
    driver
        .find(By::Id("modal-section-name"))
        .await
        .context("instruction-section modal did not open")?
        .send_keys(name)
        .await?;
    click_scrolled(driver, "modal-save").await?;
    Ok(())
}

/// Open the ingredient modal in "add" mode.
async fn open_ingredient_modal(driver: &WebDriver) -> anyhow::Result<()> {
    click_scrolled(driver, "add-ingredient").await?;
    driver
        .find(By::Id("modal-name"))
        .await
        .context("ingredient modal did not open")?;
    Ok(())
}

/// Texts of the ingredient rows shown in the editor list.
async fn ingredient_row_texts(driver: &WebDriver) -> anyhow::Result<Vec<String>> {
    let rows = driver.find_all(By::Css("#ingredient-rows .ingredient-row")).await?;
    let mut texts = Vec::new();
    for row in rows {
        texts.push(row.text().await?.replace('\n', " "));
    }
    Ok(texts)
}

/// Texts of the instruction steps shown in the editor list.
async fn step_texts(driver: &WebDriver) -> anyhow::Result<Vec<String>> {
    let rows = driver.find_all(By::Css("#step-rows .step-row .step-text")).await?;
    let mut texts = Vec::new();
    for row in rows {
        texts.push(row.text().await?);
    }
    Ok(texts)
}

async fn assert_shell(driver: &WebDriver) -> anyhow::Result<()> {
    driver
        .find(By::Id("bottom-nav"))
        .await
        .context("app shell (bottom navigation) did not render")?;
    driver
        .find(By::Css(".wallpaper"))
        .await
        .context("app shell (wallpaper) did not render")?;
    for tab in ["nav-recipes", "nav-plan", "nav-grocery", "nav-settings"] {
        driver
            .find(By::Id(tab))
            .await
            .with_context(|| format!("nav tab '{tab}' missing"))?;
    }
    // The browser tab is named and shows the favicon.
    let title = driver.title().await?;
    anyhow::ensure!(
        title == "Bouedig",
        "tab title should be 'Bouedig', got '{title}'"
    );
    driver
        .find(By::Css("link[rel='icon']"))
        .await
        .context("favicon <link> missing from the document head")?;
    Ok(())
}

/// Assert the currently open detail page shows the given recipe name with
/// its structured ingredients/instructions and the full header bar.
async fn assert_detail_view(
    driver: &WebDriver,
    name: &str,
    expect_instructions: &[&str],
) -> anyhow::Result<()> {
    let h1 = driver.find(By::Css(".detail-name")).await?;
    let shown = h1.text().await?;
    anyhow::ensure!(shown == name, "detail shows '{shown}', expected '{name}'");
    // Header bar: all actions wired, no placeholders left.
    driver.find(By::Id("hdr-back")).await?;
    driver.find(By::Id("hdr-share")).await?;
    driver.find(By::Id("hdr-mealplan")).await?;
    driver.find(By::Id("hdr-cart")).await?;
    driver.find(By::Id("hdr-edit")).await?;
    driver.find(By::Id("hdr-delete")).await?;
    let placeholders = driver
        .find_all(By::Css(".detail-header .hdr-btn.ph"))
        .await?;
    anyhow::ensure!(
        placeholders.is_empty(),
        "detail header still has {} placeholder buttons",
        placeholders.len()
    );
    // Grouped ingredient list with bullet items.
    let list = driver
        .find(By::Id("ingredient-list"))
        .await
        .context("ingredient list missing")?;
    let text = list.text().await?;
    anyhow::ensure!(
        text.contains("200 g Flour"),
        "ingredient line missing from detail: '{text}'"
    );
    anyhow::ensure!(text.contains("Milk"), "ingredient 'Milk' missing: '{text}'");
    anyhow::ensure!(
        text.contains("Batter"),
        "section title missing from detail: '{text}'"
    );
    // Numbered instructions.
    let steps = driver
        .find(By::Id("instruction-list"))
        .await
        .context("instruction list missing")?;
    let text = steps.text().await?;
    anyhow::ensure!(
        text.contains("Cooking"),
        "instruction section title missing from detail: '{text}'"
    );
    for expected in expect_instructions {
        anyhow::ensure!(
            text.contains(expected),
            "instruction '{expected}' missing from detail: '{text}'"
        );
    }
    // Meta sections (filled in by the editor flow).
    driver
        .find(By::Id("detail-yield"))
        .await
        .context("Yield section missing from detail")?;
    driver
        .find(By::Id("detail-source"))
        .await
        .context("Source section missing from detail")?;
    driver
        .find(By::Id("detail-notes"))
        .await
        .context("Notes section missing from detail")?;
    Ok(())
}

async fn open_headless_firefox() -> anyhow::Result<WebDriver> {
    let mut caps = Capabilities::new();
    caps.set("browserName", serde_json::json!("firefox"))?;
    caps.set(
        "moz:firefoxOptions",
        serde_json::json!({ "args": ["--headless", "--width=1280", "--height=800"] }),
    )?;
    let driver = WebDriver::new(webdriver_url(), caps).await?;
    // Make every subsequent `find` poll for up to 30s (wasm boot, fetches…).
    driver
        .set_implicit_wait_timeout(Duration::from_secs(30))
        .await?;
    Ok(driver)
}

/// Wait until the current URL path equals `path` (router navigation).
async fn wait_for_url_path(driver: &WebDriver, path: &str) -> anyhow::Result<()> {
    wait_for_url_path_if(driver, &|p| p == path).await
}

/// Wait until the current URL path starts with `prefix` (e.g. /recipe/).
async fn wait_for_url_path_prefix(driver: &WebDriver, prefix: &str) -> anyhow::Result<()> {
    wait_for_url_path_if(driver, &|p| p.starts_with(prefix)).await
}

async fn wait_for_url_path_if(
    driver: &WebDriver,
    matches: &impl Fn(&str) -> bool,
) -> anyhow::Result<()> {
    for _ in 0..50 {
        let url = driver.current_url().await?;
        if matches(url.path()) {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let url = driver.current_url().await?;
    anyhow::bail!("navigation never happened (at {})", url)
}

/// Poll TCP until something is listening (backend or geckodriver).
async fn wait_for_port(addr: &str) -> anyhow::Result<()> {
    for _ in 0..150 {
        if tokio::net::TcpStream::connect(addr).await.is_ok() {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    anyhow::bail!("nothing listening on {addr}")
}

/// Poll `GET /api/grocery` (i.e. the database) until `name` exists and, when
/// given, has the expected `bought` state.
async fn poll_grocery(
    http: &reqwest::Client,
    base: &str,
    name: &str,
    bought: Option<bool>,
) -> anyhow::Result<()> {
    let mut last = None;
    for _ in 0..50 {
        let items: Vec<GroceryItem> = http
            .get(format!("{base}/api/grocery"))
            .send()
            .await?
            .json()
            .await?;
        let found = items
            .iter()
            .find(|i| i.name == name)
            .is_some_and(|i| bought.is_none_or(|b| i.bought == b));
        if found {
            return Ok(());
        }
        last = Some(items);
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    anyhow::bail!(
        "grocery item '{name}' (bought={bought:?}) never appeared in the database; last items: {:?}",
        last.unwrap_or_default()
    )
}

/// Poll `GET /api/grocery` until `name` is gone from the database.
async fn poll_grocery_gone(http: &reqwest::Client, base: &str, name: &str) -> anyhow::Result<()> {
    for _ in 0..50 {
        let items: Vec<GroceryItem> = http
            .get(format!("{base}/api/grocery"))
            .send()
            .await?
            .json()
            .await?;
        if !items.iter().any(|i| i.name == name) {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    anyhow::bail!("grocery item '{name}' never disappeared from the database")
}

/// Texts of the grocery rows currently rendered in the shopping tab.
async fn grocery_item_texts(driver: &WebDriver) -> anyhow::Result<Vec<String>> {
    let rows = driver
        .find_all(By::Css("#grocery-list li.grocery-item"))
        .await?;
    let mut texts = Vec::new();
    for row in rows {
        texts.push(row.text().await?.replace('\n', " "));
    }
    Ok(texts)
}

/// Poll `GET /api/recipes/{id}` until the recipe carries the expected name.
async fn poll_detail(
    http: &reqwest::Client,
    base: &str,
    id: i64,
    name: &str,
) -> anyhow::Result<()> {
    for _ in 0..50 {
        if let Ok(detail) = http
            .get(format!("{base}/api/recipes/{id}"))
            .send()
            .await
        {
            if detail.status().is_success() {
                let detail: RecipeDetail = detail.json().await?;
                if detail.name == name {
                    return Ok(());
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    anyhow::bail!("recipe {id} never became '{name}' in the database")
}

/// Like `poll_detail` but returns the detail (with image fields).
async fn poll_detail_full(
    http: &reqwest::Client,
    base: &str,
    id: i64,
) -> anyhow::Result<RecipeDetail> {
    for _ in 0..50 {
        let detail: RecipeDetail = http
            .get(format!("{base}/api/recipes/{id}"))
            .send()
            .await?
            .json()
            .await?;
        return Ok(detail);
    }
    unreachable!()
}

/// Locate the web bundle produced by `dx build`. The Justfile exports
/// `BOUEDIG_DIST_DIR`; fall back to the conventional output locations.
fn find_web_bundle() -> anyhow::Result<std::path::PathBuf> {
    if let Ok(dir) = std::env::var("BOUEDIG_DIST_DIR") {
        return Ok(dir.into());
    }
    let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    for candidate in [
        "../target/dx/frontend-web/debug/web/public",
        "../target/dx/frontend-web/release/web/public",
    ] {
        let path = manifest.join(candidate);
        if path.is_dir() {
            return Ok(path);
        }
    }
    anyhow::bail!(
        "web bundle not found - run `just build-web` (or `just test-e2e`) first"
    )
}

/// A 1x1 red PNG, hardcoded (no image crate needed in the test suite).
fn tiny_png() -> Vec<u8> {
    const B64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";
    fn b64_decode(input: &str) -> Vec<u8> {
        const TABLE: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = Vec::new();
        let mut buf = 0u32;
        let mut bits = 0u32;
        for c in input.bytes() {
            if c == b'=' {
                break;
            }
            let v = TABLE.iter().position(|t| *t == c).unwrap() as u32;
            buf = (buf << 6) | v;
            bits += 6;
            if bits >= 8 {
                bits -= 8;
                out.push((buf >> bits) as u8);
            }
        }
        out
    }
    b64_decode(B64)
}

/// The seven dates of the Sat→Fri week the app opens on (mirrors the
/// clients' `initial_week_offset`: Friday from 17:00 counts as next week —
/// planning time).
fn initial_plan_week() -> [String; 7] {
    use chrono::{Datelike, Timelike};
    let now = chrono::Local::now();
    let offset: i64 = if now.weekday() == chrono::Weekday::Fri && now.hour() >= 17 {
        1
    } else {
        0
    };
    let days_since_saturday = (now.weekday().num_days_from_monday() + 2) % 7;
    let start = now.date_naive()
        - chrono::Duration::days(days_since_saturday as i64)
        + chrono::Duration::weeks(offset);
    std::array::from_fn(|i| {
        (start + chrono::Duration::days(i as i64))
            .format("%Y-%m-%d")
            .to_string()
    })
}

/// Wait for the wasm meal plan to render its seven day sections.
async fn wait_for_plan_render(driver: &thirtyfour::WebDriver) -> anyhow::Result<()> {
    for _ in 0..50 {
        let count = driver
            .execute(
                "return document.querySelectorAll('.plan-day').length;",
                Vec::<serde_json::Value>::new(),
            )
            .await?
            .json()
            .as_i64()
            .context("day count not a number")?;
        if count == 7 {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    anyhow::bail!("meal plan week pager did not render 7 sections")
}

/// Dragging a planned card from one day onto another moves the entry
/// (DELETE + re-add under the hood) and does NOT navigate to the recipe.
#[tokio::test(flavor = "multi_thread")]
async fn meal_plan_drag_move_flow() -> anyhow::Result<()> {
    let addr = spawn_test_backend().await?;
    let base = format!("http://{addr}");
    let http = reqwest::Client::new();

    wait_for_port(&addr.to_string()).await?;
    wait_for_port(&webdriver_addr()).await?;

    // Seed a recipe and plan it inside the week the pager opens on, so both
    // sections are always rendered (all seven days are in the DOM).
    let (status, body) = json_post(
        &http,
        &base,
        "/api/recipes",
        r#"{"name":"Draggable Stew","sections":[],"ingredients":[],"instructions":[],"instruction_sections":[],"notes":"","yield":"","source":""}"#,
    )
    .await?;
    anyhow::ensure!(status == 201, "recipe seed failed: {body}");
    let recipe_id = serde_json::from_str::<serde_json::Value>(&body)?["id"]
        .as_i64()
        .unwrap();
    let week = initial_plan_week();
    let date_a = week[2].clone();
    let date_b = week[3].clone();
    let status = http
        .post(format!("{base}/api/meal-plan"))
        .json(&serde_json::json!({ "date": date_a, "recipe_id": recipe_id }))
        .send()
        .await?
        .status();
    anyhow::ensure!(status.as_u16() == 201, "meal-plan seed failed: {status}");

    let driver = open_headless_firefox().await?;
    let result = (|| async {
        driver.goto(format!("{base}/meal-plan")).await?;
        wait_for_url_path(&driver, "/meal-plan").await?;
        wait_for_plan_render(&driver).await?;

        // Drag the entry by its handle onto the next day. Synthetic events
        // on the handle reach the app's own element listeners; the drop
        // coordinate is the target day's center (offscreen is fine — the
        // hit-test works on client coordinates).
        let dispatch_result = driver
            .execute(
                &format!(
                    r#"return (function () {{
                        const h = document.querySelector('#plan-day-{date_a} .plan-drag-handle');
                        if (!h) return 'no handle';
                        const cr = h.getBoundingClientRect();
                        const opts = {{ bubbles: true, cancelable: true, pointerId: 1, isPrimary: true, pointerType: 'mouse' }};
                        h.dispatchEvent(new PointerEvent('pointerdown', {{ ...opts, clientX: cr.left + 8, clientY: cr.top + 10 }}));
                        setTimeout(function () {{
                            const t = document.getElementById('plan-day-{date_b}');
                            if (!t) return;
                            const trr = t.getBoundingClientRect();
                            h.dispatchEvent(new PointerEvent('pointermove', {{ ...opts, clientX: trr.left + trr.width / 2, clientY: trr.top + trr.height / 2 }}));
                            h.dispatchEvent(new PointerEvent('pointerup', {{ ...opts, clientX: trr.left + trr.width / 2, clientY: trr.top + trr.height / 2 }}));
                        }}, 120);
                        return 'dispatched';
                    }})()"#
                ),
                Vec::<serde_json::Value>::new(),
            )
            .await?
            .json()
            .to_string();
        anyhow::ensure!(
            dispatch_result == "\"dispatched\"",
            "drag dispatch did not run: {dispatch_result}"
        );
        tokio::time::sleep(Duration::from_millis(1500)).await;

        // The entry moved to date_b and left date_a.
        let mut moved = false;
        for _ in 0..50 {
            let entries: Vec<serde_json::Value> = http
                .get(format!("{base}/api/meal-plan"))
                .send()
                .await?
                .json()
                .await?;
            let in_b = entries
                .iter()
                .any(|e| e["date"] == serde_json::json!(date_b) && e["recipe"]["id"] == serde_json::json!(recipe_id));
            let in_a = entries
                .iter()
                .any(|e| e["date"] == serde_json::json!(date_a) && e["recipe"]["id"] == serde_json::json!(recipe_id));
            if in_b && !in_a {
                moved = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        anyhow::ensure!(
            moved,
            "drag did not move the entry to {date_b}; entries now: {}",
            http.get(format!("{base}/api/meal-plan"))
                .send()
                .await?
                .text()
                .await?
        );

        // A completed drag must not open the recipe page.
        tokio::time::sleep(Duration::from_millis(400)).await;
        let url = driver.current_url().await?;
        anyhow::ensure!(
            !url.path().starts_with("/recipe/"),
            "drag trailing click navigated to {}",
            url.path()
        );
        Ok(())
    })()
    .await;
    let _ = driver.quit().await;
    result
}

/// A plain tap on a card's ≡ handle opens the "Move to day…" sheet; picking
/// another day of the open week moves the meal there, and the sheet never
/// navigates to the recipe.
#[tokio::test(flavor = "multi_thread")]
async fn meal_plan_move_sheet_flow() -> anyhow::Result<()> {
    let addr = spawn_test_backend().await?;
    let base = format!("http://{addr}");
    let http = reqwest::Client::new();

    wait_for_port(&addr.to_string()).await?;
    wait_for_port(&webdriver_addr()).await?;

    let (status, body) = json_post(
        &http,
        &base,
        "/api/recipes",
        r#"{"name":"Movable Pie","sections":[],"ingredients":[],"instructions":[],"instruction_sections":[],"notes":"","yield":"","source":""}"#,
    )
    .await?;
    anyhow::ensure!(status == 201, "recipe seed failed: {body}");
    let recipe_id = serde_json::from_str::<serde_json::Value>(&body)?["id"]
        .as_i64()
        .unwrap();
    let week = initial_plan_week();
    let date_a = week[2].clone();
    let date_b = week[4].clone();
    let status = http
        .post(format!("{base}/api/meal-plan"))
        .json(&serde_json::json!({ "date": date_a, "recipe_id": recipe_id }))
        .send()
        .await?
        .status();
    anyhow::ensure!(status.as_u16() == 201, "meal-plan seed failed: {status}");

    let driver = open_headless_firefox().await?;
    let result = (|| async {
        driver.goto(format!("{base}/meal-plan")).await?;
        wait_for_url_path(&driver, "/meal-plan").await?;
        wait_for_plan_render(&driver).await?;

        // Plain click on the handle (no drag): the sheet opens and the
        // recipe does NOT open.
        driver
            .find(By::Css(&format!(
                "#plan-day-{date_a} .plan-drag-handle"
            )))
            .await?
            .click()
            .await?;
        tokio::time::sleep(Duration::from_millis(600)).await;
        let sheet_title = driver
            .find(By::Css(".sheet-title"))
            .await
            .context("the move sheet did not open")?
            .text()
            .await?;
        anyhow::ensure!(
            sheet_title.contains("Movable Pie"),
            "unexpected sheet title: {sheet_title}"
        );
        let rows = driver
            .execute(
                "return document.querySelectorAll('.sheet .day-btn').length;",
                Vec::<serde_json::Value>::new(),
            )
            .await?
            .json()
            .as_i64()
            .context("row count not a number")?;
        anyhow::ensure!(
            rows == 7,
            "the move sheet must list the week's 7 days, got {rows}"
        );

        // Pick another day: the entry moves.
        driver
            .find(By::Id(&format!("move-day-{date_b}")))
            .await?
            .click()
            .await?;
        let mut moved = false;
        for _ in 0..50 {
            let entries: Vec<serde_json::Value> = http
                .get(format!("{base}/api/meal-plan"))
                .send()
                .await?
                .json()
                .await?;
            let in_b = entries
                .iter()
                .any(|e| e["date"] == serde_json::json!(date_b) && e["recipe"]["id"] == serde_json::json!(recipe_id));
            let in_a = entries
                .iter()
                .any(|e| e["date"] == serde_json::json!(date_a) && e["recipe"]["id"] == serde_json::json!(recipe_id));
            if in_b && !in_a {
                moved = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        anyhow::ensure!(
            moved,
            "move sheet did not move the entry to {date_b}; entries now: {}",
            http.get(format!("{base}/api/meal-plan"))
                .send()
                .await?
                .text()
                .await?
        );

        // The sheet tap must not navigate to the recipe page.
        tokio::time::sleep(Duration::from_millis(400)).await;
        let url = driver.current_url().await?;
        anyhow::ensure!(
            !url.path().starts_with("/recipe/"),
            "move sheet trailing click navigated to {}",
            url.path()
        );
        Ok(())
    })()
    .await;
    let _ = driver.quit().await;
    result
}

/// The Settings feedback form: pick a kind, submit a report, see it in the
/// list as unread, mark it seen, delete it — with the API asserting the
/// same lifecycle.
#[tokio::test(flavor = "multi_thread")]
async fn settings_feedback_flow() -> anyhow::Result<()> {
    let addr = spawn_test_backend().await?;
    let base = format!("http://{addr}");
    let http = reqwest::Client::new();

    wait_for_port(&addr.to_string()).await?;
    wait_for_port(&webdriver_addr()).await?;
    let driver = open_headless_firefox().await?;
    let result = (|| async {
        driver.goto(format!("{base}/settings")).await?;
        wait_for_url_path(&driver, "/settings").await?;
        driver.find(By::Id("feedback-text")).await
            .context("feedback form missing")?;

        // Pick the "feature" kind and submit a report.
        driver.find(By::Id("feedback-kind-feature")).await?.click().await?;
        driver
            .find(By::Id("feedback-text"))
            .await?
            .send_keys("Please add a dark mode toggle")
            .await?;
        driver.find(By::Id("feedback-send")).await?.click().await?;

        // The success status and the unread list entry appear.
        let mut appeared = false;
        for _ in 0..25 {
            let status = driver.find(By::Id("feedback-status")).await?;
            if status.text().await?.contains("Thanks") {
                appeared = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        anyhow::ensure!(appeared, "no success status after submitting feedback");
        let entry = driver
            .find(By::XPath(
                "//ul[@id='feedback-list']/li[contains(., 'dark mode toggle')]",
            ))
            .await
            .context("submitted report missing from the list")?;
        let entry_text = entry.text().await?;
        println!("FEEDBACK ENTRY TEXT: {entry_text:?}");
        // text() returns the CSS-rendered text, so the kind comes back
        // capitalized.
        let lowered = entry_text.to_lowercase();
        anyhow::ensure!(
            lowered.contains("feature") && lowered.contains("new"),
            "the entry must show its kind and unread state"
        );

        // The API holds the report with the client's version attached.
        let (status, body) =
            json_get(&http, &base, "/api/feedback").await?;
        anyhow::ensure!(status == 200, "GET /api/feedback answered {status}");
        let list: serde_json::Value = serde_json::from_str(&body)?;
        let items = list.as_array().unwrap();
        anyhow::ensure!(items.len() == 1, "expected one report: {body}");
        anyhow::ensure!(
            items[0]["kind"] == "feature" && !items[0]["seen"].as_bool().unwrap(),
            "unexpected report: {body}"
        );
        anyhow::ensure!(
            items[0]["app_version"].as_str().unwrap_or("").len() >= 3,
            "app version missing: {body}"
        );
        let id = items[0]["id"].as_i64().context("report id missing")?;

        // Mark it seen: the unread pill disappears.
        driver.find(By::Id(format!("feedback-seen-{id}"))).await?.click().await?;
        let mut seen = false;
        for _ in 0..25 {
            let text = driver
                .find(By::XPath(
                    "//ul[@id='feedback-list']/li[contains(., 'dark mode toggle')]",
                ))
                .await?
                .text()
                .await?;
            if !text.contains("new") {
                seen = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        anyhow::ensure!(seen, "the report never became seen");

        // Delete it: the list empties and the API agrees.
        driver.find(By::Id(format!("feedback-del-{id}"))).await?.click().await?;
        wait_for_gone(&driver, "#feedback-list li").await?;
        let (status, body) = json_get(&http, &base, "/api/feedback").await?;
        anyhow::ensure!(status == 200, "GET /api/feedback answered {status}");
        anyhow::ensure!(
            serde_json::from_str::<serde_json::Value>(&body)?
                .as_array()
                .unwrap()
                .is_empty(),
            "report was not deleted: {body}"
        );
        Ok(())
    })()
    .await;
    let _ = driver.quit().await;
    result
}

/// Instant client updates: a change made by another user (raw API call)
/// appears on an open grocery page within ~2 seconds — the SSE stream
/// triggers the refetch, faster than the 5s fallback poll could.
#[tokio::test(flavor = "multi_thread")]
async fn grocery_live_update_flow() -> anyhow::Result<()> {
    let addr = spawn_test_backend().await?;
    let base = format!("http://{addr}");
    let http = reqwest::Client::new();

    wait_for_port(&addr.to_string()).await?;
    wait_for_port(&webdriver_addr()).await?;
    let driver = open_headless_firefox().await?;
    let result = (|| async {
        driver.goto(format!("{base}/grocery")).await?;
        wait_for_url_path(&driver, "/grocery").await?;
        // The wasm client needs a moment to boot; the FAB exists as soon as
        // the page is interactive (an empty list renders the empty state
        // instead of the list element).
        let mut list_ready = false;
        for _ in 0..40 {
            if driver.find(By::Id("grocery-fab-add")).await.is_ok() {
                list_ready = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        anyhow::ensure!(list_ready, "grocery page never became interactive");

        // Another user adds an item through the raw API — no browser action.
        let (status, _) = json_post(
            &http,
            &base,
            "/api/grocery",
            r#"{"name":"Live update pear"}"#,
        )
        .await?;
        anyhow::ensure!(status == 201, "seed add failed: {status}");

        // The open page must show the row well inside the 5s fallback-poll
        // window, proving the SSE push did the work.
        let mut appeared = false;
        for _ in 0..8 {
            if driver
                .find(By::XPath("//li[contains(., 'Live update pear')]"))
                .await
                .is_ok()
            {
                appeared = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
        anyhow::ensure!(
            appeared,
            "the live update never appeared on the open page in time"
        );
        // Leave the page before quitting: the open EventSource otherwise
        // keeps the browser shutdown hanging for minutes.
        driver.goto("about:blank").await?;
        Ok(())
    })()
    .await;
    let _ = driver.quit().await;
    result
}

/// Grocery group layout prefs: moving a group up reorders the list, and
/// both the order and a group's collapsed state survive a page reload
/// (device-local persistence).
#[tokio::test(flavor = "multi_thread")]
async fn grocery_group_prefs_flow() -> anyhow::Result<()> {
    let addr = spawn_test_backend().await?;
    let base = format!("http://{addr}");
    let http = reqwest::Client::new();

    wait_for_port(&addr.to_string()).await?;
    wait_for_port(&webdriver_addr()).await?;

    // Seed one item in each of two known groups (explicit categories skip
    // the classifier, so the groups are deterministic).
    for (name, category) in [("Apple", "Fruits"), ("Rice", "Pantry")] {
        let payload = format!(r#"{{"name":"{name}","category":"{category}"}}"#);
        let (status, _) = json_post(&http, &base, "/api/grocery", &payload).await?;
        anyhow::ensure!(status == 201, "seed add failed: {status}");
    }

    let driver = open_headless_firefox().await?;
    let result = (|| async {
        let group_names = |driver: &WebDriver| {
            let driver = driver.clone();
            async move {
                let elements = driver
                    .find_all(By::Css(".grocery-groups .group-name"))
                    .await?;
                let mut names = Vec::new();
                for el in elements {
                    names.push(el.text().await?);
                }
                Ok::<Vec<String>, anyhow::Error>(names)
            }
        };

        driver.goto(format!("{base}/grocery")).await?;
        wait_for_url_path(&driver, "/grocery").await?;
        let mut ready = false;
        for _ in 0..40 {
            if !driver
                .find_all(By::Css(".grocery-groups .group-name"))
                .await?
                .is_empty()
            {
                ready = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        anyhow::ensure!(ready, "grocery groups never rendered");
        anyhow::ensure!(
            group_names(&driver).await? == ["Fruits", "Pantry"],
            "expected first-seen order"
        );

        // Move Pantry up: the swap is visible immediately...
        driver
            .find(By::XPath(
                "//button[contains(@class, 'grocery-group')][.//span[text()='Pantry']]\
                 /span[@class='group-move'][text()='↑']",
            ))
            .await?
            .click()
            .await?;
        tokio::time::sleep(Duration::from_millis(400)).await;
        anyhow::ensure!(
            group_names(&driver).await? == ["Pantry", "Fruits"],
            "move up did not reorder the groups"
        );

        // ...and survives a reload (the whole point of the persistence).
        driver.refresh().await?;
        wait_for_url_path(&driver, "/grocery").await?;
        let mut persisted = false;
        for _ in 0..40 {
            let names = group_names(&driver).await?;
            if names == ["Pantry", "Fruits"] {
                persisted = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        anyhow::ensure!(
            persisted,
            "the moved order did not survive a reload: {:?}",
            group_names(&driver).await?
        );

        // Collapse a group: its items disappear, and the collapsed state
        // survives a reload too.
        driver
            .find(By::XPath(
                "//button[contains(@class, 'grocery-group')][.//span[text()='Pantry']]",
            ))
            .await?
            .click()
            .await?;
        tokio::time::sleep(Duration::from_millis(400)).await;
        anyhow::ensure!(
            driver
                .find(By::XPath(
                    "//div[contains(@class, 'grocery-card')][.//span[text()='Pantry']]//ul",
                ))
                .await
                .is_err(),
            "Pantry must be collapsed"
        );
        driver.refresh().await?;
        wait_for_url_path(&driver, "/grocery").await?;
        let mut collapsed = false;
        for _ in 0..40 {
            let hidden = driver
                .find(By::XPath(
                    "//div[contains(@class, 'grocery-card')][.//span[text()='Pantry']]//ul",
                ))
                .await
                .is_err();
            let visible_fruits = driver
                .find(By::XPath(
                    "//div[contains(@class, 'grocery-card')][.//span[text()='Fruits']]//li",
                ))
                .await
                .is_ok();
            if hidden && visible_fruits {
                collapsed = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        anyhow::ensure!(collapsed, "the collapsed state did not survive a reload");
        Ok(())
    })()
    .await;
    let _ = driver.quit().await;
    result
}

/// The meal plan's week button: one press adds every planned recipe's
/// ingredients for the open week to the shopping list, merged by name+unit
/// and stamped with the recipe provenance.
#[tokio::test(flavor = "multi_thread")]
async fn meal_plan_week_to_list_flow() -> anyhow::Result<()> {
    use chrono::Datelike;
    let addr = spawn_test_backend().await?;
    let base = format!("http://{addr}");
    let http = reqwest::Client::new();

    wait_for_port(&addr.to_string()).await?;
    wait_for_port(&webdriver_addr()).await?;

    // Two recipes with an overlapping ingredient: "flour" must merge into
    // ONE row of 400 g (200 + 200) instead of two rows.
    for (name, ingredients) in [
        (
            "Week Pasta",
            r#"[{"quantity":200.0,"unit":"g","name":"flour"},{"quantity":2.0,"unit":"tbsp","name":"olive oil"}]"#,
        ),
        (
            "Week Soup",
            r#"[{"quantity":200.0,"unit":"g","name":"flour"},{"quantity":null,"unit":null,"name":"onion"}]"#,
        ),
    ] {
        let payload = format!(
            r#"{{"name":"{name}","ingredients":{ingredients},"instructions":[]}}"#
        );
        let response = http
            .post(format!("{base}/api/recipes"))
            .header("content-type", "application/json")
            .body(payload)
            .send()
            .await?;
        anyhow::ensure!(
            response.status().is_success(),
            "recipe create failed: {}",
            response.status()
        );
    }
    let recipes: Vec<serde_json::Value> = http
        .get(format!("{base}/api/recipes"))
        .send()
        .await?
        .json()
        .await?;
    anyhow::ensure!(recipes.len() == 2, "expected the two seeded recipes");
    let pasta_id = recipes[0]["id"].as_i64().context("pasta id")?;
    let soup_id = recipes[1]["id"].as_i64().context("soup id")?;

    let driver = open_headless_firefox().await?;
    let result = (|| async {
        driver.goto(format!("{base}/meal-plan")).await?;
        wait_for_url_path(&driver, "/meal-plan").await?;

        // If the app opened on next week (Friday evening), jump to today —
        // the planned meals live on the current week.
        if let Ok(today_btn) = driver.find(By::Id("plan-week-today")).await {
            today_btn.click().await?;
        }

        // Plan the two recipes on the first two days of the week the app is
        // currently showing. The dates come from the BROWSER's clock (the
        // app's "today") so a midnight flip mid-suite can't desync them;
        // if the button still isn't enabled, the flip happened mid-flight —
        // re-read and re-plan once.
        for attempt in 0..2 {
            let browser_today: String = driver
                .execute(
                    "return new Date().toLocaleDateString('sv');",
                    Vec::<serde_json::Value>::new(),
                )
                .await?
                .json()
                .as_str()
                .context("browser date missing")?
                .to_string();
            let today = chrono::NaiveDate::parse_from_str(&browser_today, "%Y-%m-%d")
                .context("bad browser date")?;
            // Days back to the week's Saturday: Sun=0 → 1 … Sat=6 → 0.
            let days_back = (today.weekday().num_days_from_sunday() + 1) % 7;
            let saturday = today - chrono::Duration::days(days_back as i64);
            let sunday = saturday + chrono::Duration::days(1);
            for (date, recipe_id) in [
                (saturday.format("%Y-%m-%d").to_string(), pasta_id),
                (sunday.format("%Y-%m-%d").to_string(), soup_id),
            ] {
                let payload = format!(r#"{{"date":"{date}","recipe_id":{recipe_id}}}"#);
                let (status, body) =
                    json_post(&http, &base, "/api/meal-plan", &payload).await?;
                anyhow::ensure!(status == 201, "meal plan add failed: {body}");
            }

            let shop = driver.find(By::Id("plan-week-shop")).await?;
            let mut enabled = false;
            for _ in 0..25 {
                if shop.is_enabled().await? {
                    enabled = true;
                    break;
                }
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
            if enabled {
                break;
            }
            anyhow::ensure!(attempt == 0, "the week button never became enabled");
        }

        // The cart button opens the confirmation modal; Add fires.
        let shop = driver.find(By::Id("plan-week-shop")).await?;
        shop.click().await?;
        driver
            .find(By::Id("plan-week-confirm"))
            .await?
            .click()
            .await?;

        // The result note appears...
        let mut noted = false;
        for _ in 0..40 {
            if let Ok(note) = driver.find(By::Css(".plan-note")).await {
                if note.text().await?.contains("Added") {
                    noted = true;
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        anyhow::ensure!(noted, "no result note after the week add");

        // ...and the list holds the merged ingredients: 400 g flour
        // (200 + 200), 2 tbsp olive oil, one plain onion.
        let (status, body) = json_get(&http, &base, "/api/grocery").await?;
        anyhow::ensure!(status == 200, "grocery fetch failed: {status}");
        let items: Vec<serde_json::Value> = serde_json::from_str(&body)?;
        anyhow::ensure!(items.len() == 3, "expected 3 merged rows: {body}");
        let flour = items
            .iter()
            .find(|i| i["name"] == "flour")
            .context("flour missing")?;
        anyhow::ensure!(
            flour["quantity"] == 400.0 && flour["unit"] == "g",
            "flour must merge to 400 g: {flour}"
        );
        let oil = items
            .iter()
            .find(|i| i["name"] == "olive oil")
            .context("olive oil missing")?;
        anyhow::ensure!(oil["quantity"] == 2.0 && oil["unit"] == "tbsp", "{oil}");
        let onion = items
            .iter()
            .find(|i| i["name"] == "onion")
            .context("onion missing")?;
        anyhow::ensure!(onion["quantity"].is_null(), "{onion}");
        // Provenance: every row knows which recipe it came from.
        for item in &items {
            anyhow::ensure!(
                item["recipe"]["id"].is_null() == false,
                "provenance missing: {item}"
            );
        }
        Ok(())
    })()
    .await;
    let _ = driver.quit().await;
    result
}

/// Feedback #3: renaming an item onto another item's name must merge the
/// two rows — quantities add up and the duplicate disappears.
#[tokio::test(flavor = "multi_thread")]
async fn grocery_rename_merge_flow() -> anyhow::Result<()> {
    let addr = spawn_test_backend().await?;
    let base = format!("http://{addr}");
    let http = reqwest::Client::new();

    wait_for_port(&addr.to_string()).await?;
    wait_for_port(&webdriver_addr()).await?;

    for payload in [
        r#"{"name":"Red lentils","quantity":500.0,"unit":"g"}"#,
        r#"{"name":"Lentils","quantity":200.0,"unit":"g"}"#,
    ] {
        let (status, _) = json_post(&http, &base, "/api/grocery", payload).await?;
        anyhow::ensure!(status == 201, "seed add failed: {status}");
    }

    let driver = open_headless_firefox().await?;
    let result = (|| async {
        driver.goto(format!("{base}/grocery")).await?;
        wait_for_url_path(&driver, "/grocery").await?;
        let mut ready = false;
        for _ in 0..40 {
            if driver
                .find(By::XPath("//li[contains(., 'Red lentils')]"))
                .await
                .is_ok()
            {
                ready = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        anyhow::ensure!(ready, "the seeded rows never rendered");

        // Tap the Red lentils row: the edit sheet opens. Rename it onto the
        // other row's name and save.
        driver
            .find(By::XPath("//li[contains(., 'Red lentils')]"))
            .await?
            .click()
            .await?;
        let name_input = driver.find(By::Id("sheet-item-name")).await?;
        name_input.clear().await?;
        name_input.send_keys("Lentils").await?;
        driver.find(By::Id("sheet-item-save")).await?.click().await?;
        wait_for_gone(&driver, ".sheet").await?;

        // One merged row: 500 + 200 = 700 g, no Red lentils left.
        let mut merged = false;
        for _ in 0..25 {
            let rows = driver
                .find_all(By::XPath(
                    "//li[contains(@class, 'grocery-item') and contains(., 'Lentils')]",
                ))
                .await?;
            let red_gone = driver
                .find(By::XPath("//li[contains(., 'Red lentils')]"))
                .await
                .is_err();
            if rows.len() == 1 && red_gone && rows[0].text().await?.contains("700 g") {
                merged = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        anyhow::ensure!(merged, "the rename never merged the duplicate rows");

        let (status, body) = json_get(&http, &base, "/api/grocery").await?;
        anyhow::ensure!(status == 200);
        let items: Vec<serde_json::Value> = serde_json::from_str(&body)?;
        anyhow::ensure!(items.len() == 1, "expected one merged row: {body}");
        anyhow::ensure!(
            items[0]["name"] == "Lentils" && items[0]["quantity"] == 700.0,
            "wrong merged row: {body}"
        );
        Ok(())
    })()
    .await;
    let _ = driver.quit().await;
    result
}

/// Read the meal plan's week title, retrying while the wasm render leaves
/// it transiently empty (a plain text() call can race the render and
/// return "" for seconds after boot).
async fn week_title_text(driver: &WebDriver) -> anyhow::Result<String> {
    // Read via JS textContent: the WebDriver text() visibility filter has
    // been observed returning "" for this rendered span on Firefox.
    for _ in 0..25 {
        let raw = driver
            .execute(
                "return document.querySelector('.plan-week-title')?.textContent ?? '';",
                Vec::<serde_json::Value>::new(),
            )
            .await?
            .json()
            .as_str()
            .unwrap_or_default()
            .to_string();
        if !raw.is_empty() {
            return Ok(raw);
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    Ok(String::new())
}
