//! Passage retrieval must serve only the page versions page-mode retrieval
//! would serve: latest and unexpired. Superseding or retiring a page keeps
//! the old version's `page_passages` rows, so the read path has to exclude
//! them before the candidate `LIMIT`, not after it.

use jiff::{Timestamp, ToSpan};
use rusqlite::Connection;
use serde_json::json;
use sessionmunch_core::{NewPage, PageId, PagePath, ProjectId, Tier, WorkspaceId};
use sessionmunch_store::Store;
use sessionmunch_store::reader::{GlobalPassageFilter, PassageHit, f32_vec_to_bytes};
use sessionmunch_store::scope::create_explicit_scope;
use tempfile::TempDir;

const DIM: u32 = 8;

struct Fixture {
    _tmp: TempDir,
    store: Store,
    ws: WorkspaceId,
    proj: ProjectId,
}

impl Fixture {
    async fn new() -> Self {
        let tmp = TempDir::new().unwrap();
        let store = Store::open(tmp.path()).unwrap();
        let scope = create_explicit_scope(&store.writer, "ws", "main-project")
            .await
            .unwrap();
        Self {
            _tmp: tmp,
            store,
            ws: scope.workspace_id,
            proj: scope.project_id,
        }
    }

    fn page(&self, path: &str, body: &str) -> NewPage {
        NewPage {
            workspace_id: self.ws,
            project_id: self.proj,
            path: PagePath::new(path).unwrap(),
            title: "Test".to_string(),
            body: body.to_string(),
            tier: Tier::Working,
            frontmatter_json: json!({}),
            pinned: false,
            links: Vec::new(),
            author_id: None,
            expires_at: None,
            entities: Vec::new(),
            evidence: Vec::new(),
        }
    }

    async fn write(&self, path: &str, body: &str) -> PageId {
        self.store
            .writer
            .upsert_page(self.page(path, body))
            .await
            .unwrap()
    }

    /// Give every passage of `page_id` an embedding at `angle` from the query
    /// vector, so a smaller angle ranks higher in the dense stream.
    fn embed(&self, page_id: PageId, angle: f32) {
        let mut v = vec![0.0_f32; DIM as usize];
        v[0] = angle.cos();
        v[1] = angle.sin();
        let conn = Connection::open(self.store.db_path()).unwrap();
        let n = conn
            .execute(
                "INSERT INTO page_passage_embeddings (passage_id, provider, model, dim, embedding) \
                 SELECT id, 'test', 'model', ?2, ?3 FROM page_passages WHERE page_id = ?1",
                rusqlite::params![page_id.as_bytes(), i64::from(DIM), f32_vec_to_bytes(&v)],
            )
            .unwrap();
        assert!(n > 0, "fixture page must have passages to embed");
    }

    /// Scoped and global results for the same request.
    async fn both(&self, query: &str, dense: bool, limit: usize) -> [Vec<PassageHit>; 2] {
        let vector = dense.then(|| {
            let mut v = vec![0.0_f32; DIM as usize];
            v[0] = 1.0;
            v
        });
        let scoped = self
            .store
            .reader
            .search_passages_hybrid(
                self.ws,
                self.proj,
                query.to_string(),
                vector.clone(),
                "test".to_string(),
                "model".to_string(),
                DIM,
                limit,
            )
            .await
            .unwrap();
        let global = self
            .store
            .reader
            .search_passages_hybrid_global(
                GlobalPassageFilter::default(),
                query.to_string(),
                vector,
                "test".to_string(),
                "model".to_string(),
                DIM,
                limit,
            )
            .await
            .unwrap();
        [scoped, global]
    }
}

#[tokio::test]
async fn superseded_decision_is_not_served_by_the_lexical_stream() {
    let f = Fixture::new().await;
    f.write(
        "decisions/cache.md",
        "# Cache\n\nRetention quokka is seven days.",
    )
    .await;
    let current = f
        .write(
            "decisions/cache.md",
            "# Cache\n\nRetention quokka is thirty days.",
        )
        .await;

    for hits in f.both("quokka", false, 10).await {
        assert_eq!(hits.len(), 1, "only the current version may be served");
        assert_eq!(hits[0].page_id, current);
        assert!(hits[0].text.contains("thirty"));
    }
    // Text that exists only in the superseded version is absent, not cited.
    for hits in f.both("seven", false, 10).await {
        assert!(hits.is_empty());
    }
}

#[tokio::test]
async fn superseded_decision_is_not_served_by_the_dense_stream() {
    let f = Fixture::new().await;
    let old = f
        .write("decisions/db.md", "# Store\n\nWe chose the alpha engine.")
        .await;
    let current = f
        .write("decisions/db.md", "# Store\n\nWe chose the beta engine.")
        .await;
    f.embed(old, 0.0);
    f.embed(current, 0.5);

    // No lexical match, so every hit comes from the dense stream.
    for hits in f.both("nonexistentxyz", true, 10).await {
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].page_id, current);
        assert_eq!(hits[0].dense_rank, Some(1));
    }
}

/// Filtering after the candidate `LIMIT` would pass the two tests above and
/// still fail this one: the stale versions rank first in both streams and
/// fill the whole pool.
#[tokio::test]
async fn stale_versions_do_not_crowd_current_pages_out_of_the_pool() {
    let f = Fixture::new().await;
    for i in 0..12 {
        let id = f
            .write(
                "status/rolling.md",
                &format!("# S\n\nwombat wombat wombat wombat rev{i}."),
            )
            .await;
        f.embed(id, 0.0);
    }
    let rolled = f
        .write("status/rolling.md", "# S\n\nNothing pending any more.")
        .await;
    f.embed(rolled, 1.5);
    let answer = f
        .write(
            "notes/answer.md",
            "# Answer\n\nThe wombat rollout failed because the credential gate was closed on the staging host.",
        )
        .await;
    f.embed(answer, 0.3);

    for hits in f.both("wombat", true, 3).await {
        assert_eq!(hits[0].page_id, answer);
        assert_eq!(
            (hits[0].lexical_rank, hits[0].dense_rank),
            (Some(1), Some(1))
        );
        assert!(
            hits.iter()
                .all(|h| h.page_id == answer || h.page_id == rolled)
        );
    }
}

#[tokio::test]
async fn retired_page_is_not_served() {
    let f = Fixture::new().await;
    let id = f
        .write("sessions/old.md", "# Old\n\nThe numbat session.")
        .await;
    f.embed(id, 0.0);
    assert!(f.both("numbat", true, 5).await.iter().all(|h| h.len() == 1));

    let retired = f
        .store
        .writer
        .soft_delete_for_decay_if_latest(
            f.ws,
            f.proj,
            PagePath::new("sessions/old.md").unwrap(),
            id,
        )
        .await
        .unwrap();
    assert!(retired);
    for hits in f.both("numbat", true, 5).await {
        assert!(
            hits.is_empty(),
            "a retired page cannot be read back, so it must not be cited"
        );
    }
}

#[tokio::test]
async fn expired_page_is_not_served() {
    let f = Fixture::new().await;
    let now = Timestamp::now();
    for (path, expires_at) in [
        ("notes/expired.md", Some(now - 1.hour())),
        ("notes/live.md", Some(now + 1.hour())),
        ("notes/forever.md", None),
    ] {
        let mut page = f.page(path, "# Note\n\nThe bilby freeze is active.");
        page.expires_at = expires_at;
        let id = f.store.writer.upsert_page(page).await.unwrap();
        f.embed(id, 0.0);
    }
    for hits in f.both("bilby", true, 10).await {
        let mut paths: Vec<_> = hits.iter().map(|h| h.page_path.as_str()).collect();
        paths.sort_unstable();
        assert_eq!(paths, ["notes/forever.md", "notes/live.md"]);
    }
}

/// The predicate is about versions, not duplicates: a current page keeps all
/// of its matching passages, and unrelated projects stay out.
#[tokio::test]
async fn current_page_keeps_multiple_passages_and_project_isolation() {
    let f = Fixture::new().await;
    let id = f
        .write(
            "notes/steps.md",
            "# One\n\nThe potoroo step stops the service.\n\n# Two\n\nThe potoroo step restores the backup.",
        )
        .await;
    let other = create_explicit_scope(&f.store.writer, "ws", "other-project")
        .await
        .unwrap();
    let mut foreign = f.page("notes/foreign.md", "# X\n\nThe potoroo belongs elsewhere.");
    foreign.project_id = other.project_id;
    f.store.writer.upsert_page(foreign).await.unwrap();

    let [scoped, global] = f.both("potoroo", false, 10).await;
    assert_eq!(scoped.len(), 2);
    assert!(
        scoped
            .iter()
            .all(|h| h.page_id == id && h.project_id == f.proj)
    );
    assert_eq!(global.len(), 3, "global search still spans projects");
}
