//! The HTTP transport: every route the server exposes, who may call it, and
//! how it starts and stops.

use super::*;

/// Everything the HTTP routes share, assembled by [`super::run`].
pub(super) struct HttpServer<'a> {
    pub config: &'a Config,
    pub args: &'a ServeArgs,
    pub store: &'a Store,
    pub wiki: Wiki,
    pub workspace_id: WorkspaceId,
    pub project_id: ProjectId,
    pub sanitizer: Sanitizer,
    pub active_project: ActiveProject,
    pub embedder: Option<Arc<dyn Embedder>>,
    pub provider_health: ProviderHealth,
    pub consolidator: Option<Arc<Consolidator>>,
    pub admin_llm: Option<Arc<dyn LlmProvider>>,
    pub access: AccessPolicy,
    pub cors_origins: Vec<String>,
    pub in_container: bool,
}

/// The background worker that consolidates finished sessions, and the bell
/// the hook router rings when one ends.
struct ConsolidationWorker {
    notify: Arc<tokio::sync::Notify>,
    task: tokio::task::JoinHandle<()>,
}

impl HttpServer<'_> {
    /// Serve until a shutdown signal arrives, then drain.
    pub(super) async fn serve(
        self,
        server: SessionMunchServer,
        shutdown: ShutdownSignals,
    ) -> Result<()> {
        seed_active_project_fallback(&self.store.reader, &self.active_project).await;
        let bind = self
            .args
            .bind
            .clone()
            .unwrap_or_else(|| self.config.bind.clone());
        let cancel = CancellationToken::new();
        let worker = self.start_consolidation_worker(&cancel);
        let auth_state = Arc::new(self.auth_state());
        let router = self.router(
            server,
            &bind,
            &cancel,
            &auth_state,
            worker.as_ref().map(|worker| worker.notify.clone()),
        )?;

        let listener = tokio::net::TcpListener::bind(&bind)
            .await
            .with_context(|| format!("binding {bind}"))?;
        let local_addr = listener
            .local_addr()
            .context("reading bound HTTP listener address")?;
        self.report_exposure(local_addr, auth_state.enabled())?;

        let served = serve_until_shutdown(listener, router, shutdown, &cancel).await;
        cancel.cancel();
        if let Some(worker) = worker {
            stop_consolidation_worker(worker.task).await;
        }
        served
    }

    fn start_consolidation_worker(
        &self,
        cancel: &CancellationToken,
    ) -> Option<ConsolidationWorker> {
        if !self.config.consolidate_on_session_end {
            return None;
        }
        let consolidator = self.consolidator.clone()?;
        let notify = Arc::new(tokio::sync::Notify::new());
        let task = tokio::spawn(run_session_consolidation_worker(
            self.store.writer.clone(),
            consolidator,
            notify.clone(),
            cancel.child_token(),
            #[cfg(test)]
            Arc::new(tokio::sync::Notify::new()),
        ));
        info!(
            max_attempts = sessionmunch_store::SESSION_CONSOLIDATION_MAX_ATTEMPTS,
            "durable SessionEnd consolidation worker started"
        );
        Some(ConsolidationWorker { notify, task })
    }

    /// Every route, behind the auth and host checks that guard it.
    fn router(
        &self,
        server: SessionMunchServer,
        bind: &str,
        cancel: &CancellationToken,
        auth_state: &Arc<AuthState>,
        session_consolidation_notify: Option<Arc<tokio::sync::Notify>>,
    ) -> Result<axum::Router> {
        // Shared per-cwd project cache: the hook router owns it; the admin
        // router gets an awaited eviction hook so scope mutations can
        // proactively drop stale entries before the next hook re-resolves.
        let project_cache: sessionmunch_hooks::ProjectCache =
            Arc::new(tokio::sync::Mutex::new(ProjectCacheStore::default()));
        // One shared counter set: the hook path writes it, /admin/status
        // reads it. Two instances would report zeros to the operator
        // while the real counts accumulated somewhere unreachable.
        let ingest_metrics = Arc::new(sessionmunch_core::IngestMetrics::default());
        // The server owns the content-addressed artifact store under its
        // data dir and exposes it beside `/session-events`, so importers
        // on other machines can ship large sanitized payloads. The root is
        // derived from the data dir, never from a caller-supplied path.
        // The same store verifies imported artifact provenance links for
        // direct session-event ingress.
        let artifact_root = self.config.data_dir.join("artifacts");
        let artifact_store = Arc::new(ArtifactStore::open(&artifact_root)?);
        let machine = axum::Router::new()
            .nest_service("/mcp", self.mcp_service(server, cancel))
            .merge(self.hooks(
                ingest_metrics.clone(),
                project_cache.clone(),
                session_consolidation_notify,
            ))
            .merge(workstream_router(WorkstreamState {
                writer: self.store.writer.clone(),
                reader: self.store.reader.clone(),
                sanitizer: self.sanitizer.clone(),
                data_dir: self.config.data_dir.clone(),
            }))
            .merge(session_events_router(
                sessionmunch_hooks::SessionEventState {
                    writer: self.store.writer.clone(),
                    reader: self.store.reader.clone(),
                    sanitizer: self.sanitizer.clone(),
                    artifact_store: Some(artifact_store.clone()),
                },
            ))
            .merge(artifacts_router(sessionmunch_hooks::ArtifactState {
                store: artifact_store,
            }))
            .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
            .layer(axum::middleware::from_fn_with_state(
                auth_state.clone(),
                require_bearer,
            ));
        let admin = self
            .admin(bind, ingest_metrics, scope_invalidator(project_cache))
            .layer(DefaultBodyLimit::max(BOOTSTRAP_MAX_BODY_BYTES))
            .layer(axum::middleware::from_fn_with_state(
                auth_state.clone(),
                require_dual_auth,
            ));
        let base_path = normalize_prefix(&self.args.base_path);
        if base_path.is_empty() && !self.args.base_path.trim_matches('/').trim().is_empty() {
            tracing::warn!(
                raw = %self.args.base_path,
                "SESSIONMUNCH_BASE_PATH is not a safe path prefix; serving at root instead",
            );
        }
        // Symmetric warning for `--web-slug` / `SESSIONMUNCH_WEB_SLUG`. The
        // original commit only warned on `base_path` downgrade, so an
        // operator who set `SESSIONMUNCH_WEB_SLUG=/web space` would have
        // their slug silently collapsed to the empty mount with no
        // signal — same hazard as base-path.
        let web_slug_normal = normalize_prefix(&self.args.web_slug);
        if web_slug_normal.is_empty() && !self.args.web_slug.trim_matches('/').trim().is_empty() {
            tracing::warn!(
                raw = %self.args.web_slug,
                "SESSIONMUNCH_WEB_SLUG is not a safe path prefix; serving the web UI at the base-path root instead",
            );
        }
        let base_href = web_base_href(&self.args.base_path, &self.args.web_slug);
        let web = split_web_routers(
            self.args.enable_web,
            self.store.reader.clone(),
            self.wiki.clone(),
            WebMountSpec {
                web_ui_dir: self.args.web_ui_dir.as_deref(),
                cors_origins: &self.cors_origins,
                web_slug: &self.args.web_slug,
                base_href: &base_href,
                base_path: &base_path,
            },
        )?;
        let router = machine
            .merge(admin)
            .merge(public_auth_router(auth_state.clone()))
            .merge(session_auth_router(auth_state.clone()))
            .merge(internal_auth_router(auth_state.clone()))
            .merge(web.protected.layer(axum::middleware::from_fn_with_state(
                auth_state.clone(),
                require_dual_auth,
            )))
            .merge(web.public.layer(axum::middleware::from_fn_with_state(
                auth_state.clone(),
                expire_legacy_cookie_mw,
            )));
        let router = apply_host_layer(router, self.config.allowed_hosts.clone());
        // Host the entire surface under the configured base path. Empty
        // base = root (unchanged). The auth/host layers are already
        // attached to `router`, so they run for every nested route.
        let router = if base_path.is_empty() {
            router
        } else {
            axum::Router::new().nest(&base_path, router)
        };
        // Mount `/favicon.ico` at the absolute HOST root — outside the
        // auth gate, outside `--base-path`, outside the `/web` nest.
        // Browsers auto-fetch `<host>/favicon.ico` without auth headers
        // regardless of where the app is mounted; routing it under
        // `/web` (as PR #79 originally did) made it unreachable to the
        // browser's automatic fetch. Negligible info leak — the icon
        // is the same embedded PNG anyone hitting `/web` already sees.
        let router = if self.args.enable_web {
            router.merge(sessionmunch_web::favicon_router())
        } else {
            router
        };
        Ok(router)
    }

    fn mcp_service(
        &self,
        server: SessionMunchServer,
        cancel: &CancellationToken,
    ) -> StreamableHttpService<SessionMunchServer, LocalSessionManager> {
        // `Host`-header allowlist for the HTTP DNS-rebinding guard.
        // Sourced from Config (which already handles the
        // `SESSIONMUNCH_ALLOWED_HOSTS=a,b,c` env-string vs.
        // config.toml sequence forms via the string-or-vec
        // deserializer). Logged so operators can verify the
        // effective list against what they intended.
        info!(
            allowed_hosts = ?self.config.allowed_hosts,
            "HTTP Host-header allowlist"
        );
        // Default to stateless Streamable HTTP: each POST is serviced
        // independently and answered as plain `application/json`, so
        // stateless clients (OpenCode `type: "remote"`, curl) work
        // without an `mcp-remote` shim (issue #3). sessionmunch's tools
        // are pure request-response and project resolution rides the
        // in-process `ActiveProject` pointer, not the transport
        // session — so session mode buys us nothing. `--http-stateful`
        // restores rmcp's session+SSE behaviour for clients that want
        // it.
        info!(
            stateful = self.args.http_stateful,
            "MCP Streamable HTTP transport mode"
        );
        StreamableHttpService::new(
            move || Ok(server.clone()),
            LocalSessionManager::default().into(),
            StreamableHttpServerConfig::default()
                .with_cancellation_token(cancel.child_token())
                .with_allowed_hosts(self.config.allowed_hosts.clone())
                .with_legacy_session_mode(self.args.http_stateful)
                .with_json_response(!self.args.http_stateful),
        )
    }

    fn hooks(
        &self,
        ingest_metrics: Arc<sessionmunch_core::IngestMetrics>,
        project_cache: sessionmunch_hooks::ProjectCache,
        session_consolidation_notify: Option<Arc<tokio::sync::Notify>>,
    ) -> axum::Router {
        hook_router(HookState {
            ingest_metrics,
            workspace_id: self.workspace_id,
            project_id: self.project_id,
            writer: self.store.writer.clone(),
            reader: self.store.reader.clone(),
            wiki: self.wiki.clone(),
            consolidator: self.consolidator.clone(),
            sanitizer: self.sanitizer.clone(),
            project_cache,
            active_project: self.active_project.clone(),
            ingest_semaphore: Arc::new(tokio::sync::Semaphore::new(
                DEFAULT_HOOK_INGEST_MAX_IN_FLIGHT,
            )),
            ingest_gates: sessionmunch_hooks::IngestGates::default(),
            consolidate_on_session_end: self.config.consolidate_on_session_end,
            consolidate_on_compact: self.config.consolidate_on_compact,
            session_consolidation_notify,
            capture_assistant_enabled: self.config.capture_assistant,
            per_user_slots: self.config.slots.per_user,
            subagent_sessions: Arc::new(tokio::sync::Mutex::new(
                sessionmunch_hooks::SubagentSessionSet::default(),
            )),
            ingest_rate: Arc::new(tokio::sync::Mutex::new(
                sessionmunch_hooks::IngestRateLimiter::new(
                    self.config.hook_rate_per_sec.max(0.0),
                    if self.config.hook_rate_burst > 0.0 {
                        self.config.hook_rate_burst
                    } else {
                        self.config.hook_rate_per_sec.max(1.0)
                    },
                ),
            )),
            home_dir: self.config.home_dir.clone(),
            trusted_proxy_identity: trusted_proxy_identity_enabled(&self.config.auth),
            mid_session_routing: self.config.routing.mid_session,
        })
    }

    fn admin(
        &self,
        bind: &str,
        ingest_metrics: Arc<sessionmunch_core::IngestMetrics>,
        scope_invalidator: sessionmunch_mcp::ScopeInvalidator,
    ) -> axum::Router {
        admin_router_with_sweep_tuning(
            AdminState {
                ingest_metrics,
                writer: self.store.writer.clone(),
                reader: self.store.reader.clone(),
                wiki: self.wiki.clone(),
                llm: self.admin_llm.clone(),
                auto_improve_require_approval: self.config.auto_improve.require_approval,
                auto_improve_review_config: auto_improve_review_config_from_settings(
                    &self.config.auto_improve,
                ),
                embedder: self.embedder.clone(),
                provider_health: self.provider_health.clone(),
                decay_params: self.config.decay.decay_params(),
                data_dir: self.config.data_dir.clone(),
                db_path: self.store.db_path().to_path_buf(),
                bind: bind.to_owned(),
                home_dir: self.config.home_dir.clone(),
                bootstrap_lock: Arc::new(tokio::sync::Mutex::new(())),
                token_pepper: self.token_pepper(),
                active_project: self.active_project.clone(),
                scope_invalidator: Some(scope_invalidator),
                trusted_proxy_identity: trusted_proxy_identity_enabled(&self.config.auth),
            },
            self.config.decay.breadth_weight,
            self.config.decay.observation_retention(),
        )
    }

    /// Multi-rung auth assembly:
    ///   - rung 0 (no bearer_token configured) → AuthState::new
    ///     stays as-is, middleware injects anonymous actor.
    ///   - rung 1 (bearer_token set, no token_pepper) → root_actor
    ///     stamps writes with [auth].root_* identity.
    ///   - token_pepper present → unknown bearers always route through
    ///     the users-table lookup, including before the first user is
    ///     created. Admin mode separately switches on a fresh
    ///     store-backed users-exist read.
    fn auth_state(&self) -> AuthState {
        let auth = &self.config.auth;
        let root_user = non_blank(auth.root_username.as_ref());
        let root_issuer = non_blank(auth.root_issuer.as_ref());
        let mut auth_state =
            AuthState::new(auth.bearer_token.clone()).with_secure_cookie(auth.secure_cookie);
        if root_user.is_some() || root_issuer.is_some() {
            auth_state = auth_state.with_root_actor(sessionmunch_core::ActorContext {
                user: root_user.clone(),
                issuer: root_issuer,
                sub: non_blank(auth.root_subject.as_ref()),
                name: auth.root_name.clone(),
                email: auth.root_email.clone(),
                ..sessionmunch_core::ActorContext::default()
            });
        }
        if let Some(proxy_token) = non_blank(auth.actor_proxy_bearer_token.as_ref()) {
            auth_state = auth_state.with_trusted_proxy_bearer(proxy_token);
        }
        if let Some(pepper) = self.token_pepper() {
            auth_state = auth_state.with_multiuser(
                pepper,
                self.store.reader.clone(),
                self.store.writer.clone(),
            );
        }
        auth_state.with_human_runtime(
            HumanAuthRuntime {
                reader: self.store.reader.clone(),
                writer: self.store.writer.clone(),
                recovery_token_hash: auth
                    .recovery_token
                    .as_ref()
                    .map(ExposeSecret::expose_secret)
                    .filter(|token| !token.trim().is_empty())
                    .map(hash_session_secret),
                root_username: root_user.unwrap_or_else(|| "root".to_string()),
                root_name: auth.root_name.clone(),
                root_email: auth.root_email.clone(),
                reserved_passwords: reserved_human_passwords(auth),
                trusted_proxy_cidrs: self.access.trusted_proxy_cidrs.clone(),
                limiter: Arc::new(LoginLimiter::default()),
            },
            self.access.human_mode,
        )
    }

    fn token_pepper(&self) -> Option<TokenPepper> {
        non_blank(self.config.auth.token_pepper.as_ref()).map(TokenPepper::new)
    }

    /// Refuse an unsafe bind address, and warn about one that is merely risky.
    fn report_exposure(&self, local_addr: SocketAddr, auth_enabled: bool) -> Result<()> {
        let exposure = validate_http_exposure(
            local_addr,
            auth_enabled,
            self.access.human_mode,
            self.config.auth.secure_cookie,
            self.args.allow_insecure_no_auth,
            self.in_container,
        )?;
        info!(
            %local_addr,
            auth = auth_enabled,
            body_limit_mb = MAX_BODY_BYTES / 1024 / 1024,
            "MCP HTTP server ready (POST /mcp, POST /hook, Ctrl-C to stop)",
        );
        if exposure == HttpExposure::InsecureByOverride {
            tracing::warn!(
                %local_addr,
                "starting unauthenticated plain HTTP on a non-loopback address because \
                 --allow-insecure-no-auth was supplied — anyone on the network can call \
                 destructive MCP tools"
            );
        } else if exposure == HttpExposure::UndeterminedInContainer {
            tracing::warn!(
                %local_addr,
                "no SESSIONMUNCH_AUTH_TOKEN configured. Inside a container the bind address \
                 cannot show whether this port reaches the network — that is decided by \
                 the host publish spec. If you published it with `-p 127.0.0.1:49374:49374` \
                 you are fine; if you published it on 0.0.0.0 or to a LAN address, anyone \
                 on the network can call destructive MCP tools. Generate a token with \
                 `sessionmunch generate-auth-token` and set SESSIONMUNCH_AUTH_TOKEN"
            );
        } else if auth_enabled && !local_addr.ip().is_loopback() {
            // Auth IS configured but the server is reachable from
            // the network on plain HTTP. Machine bearer credentials
            // ride cleartext — sniffable on the LAN. Advise the
            // operator to front with a TLS proxy. One-shot log at
            // startup, not refusal to serve (operators may be testing,
            // behind their own proxy already, etc.).
            tracing::warn!(
                %local_addr,
                "authentication is enabled but the server is bound to a \
                 non-loopback address on plain HTTP — bearer credentials travel \
                 cleartext on the network. Front sessionmunch with a TLS-terminating \
                 reverse proxy (Caddy, Cloudflare Tunnel, nginx). See \
                 docs/https-via-proxy.md for copy-paste templates."
            );
        }
        Ok(())
    }
}

fn non_blank(value: Option<&String>) -> Option<String> {
    value.filter(|value| !value.trim().is_empty()).cloned()
}

/// Drops cached cwd lookups for a project or workspace that just moved, so
/// the next hook re-resolves it.
fn scope_invalidator(
    cache: sessionmunch_hooks::ProjectCache,
) -> sessionmunch_mcp::ScopeInvalidator {
    Arc::new(
        move |target: ScopeInvalidation| -> std::pin::Pin<
            Box<dyn std::future::Future<Output = ()> + Send + 'static>,
        > {
            let cache = cache.clone();
            Box::pin(async move {
                cache.lock().await.retain(|_, v| match target {
                    ScopeInvalidation::Project(proj) => v.1 != proj,
                    ScopeInvalidation::Workspace(ws) => v.0 != ws,
                });
            })
        },
    )
}

async fn serve_until_shutdown(
    listener: tokio::net::TcpListener,
    router: axum::Router,
    mut shutdown: ShutdownSignals,
    cancel: &CancellationToken,
) -> Result<()> {
    let shutdown_cancel = cancel.clone();
    let serve = axum::serve(
        listener,
        router.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(async move {
        let signal = shutdown.recv().await;
        info!(signal, "shutdown signal received; draining");
        shutdown_cancel.cancel();
    })
    .into_future();
    let mut serve = std::pin::pin!(serve);
    // Bound the drain. axum waits for every in-flight connection
    // to close, and a stateful or SSE MCP client never closes one
    // on its own — without this the shutdown outlives the
    // supervisor's own patience and ends in SIGKILL (#699).
    tokio::select! {
        result = &mut serve => Ok(result?),
        () = async {
            cancel.cancelled().await;
            tokio::time::sleep(SHUTDOWN_GRACE).await;
        } => {
            tracing::warn!(
                grace_secs = SHUTDOWN_GRACE.as_secs(),
                "connections still open past the shutdown grace period; exiting anyway"
            );
            Ok(())
        }
    }
}

async fn stop_consolidation_worker(task: tokio::task::JoinHandle<()>) {
    // Bounded like the drain above. The worker can be parked in
    // `claim_session_consolidation` or `release_session_consolidation`,
    // neither of which races the cancellation, behind the
    // single-writer actor's queue — an unbounded join here would
    // sit outside the shutdown bound entirely (#699).
    match tokio::time::timeout(SHUTDOWN_GRACE, task).await {
        Ok(Ok(())) => {}
        Ok(Err(error)) => {
            tracing::warn!(%error, "SessionEnd consolidation worker join failed");
        }
        Err(_) => tracing::warn!(
            grace_secs = SHUTDOWN_GRACE.as_secs(),
            "SessionEnd consolidation worker did not stop within the shutdown \
             grace period; exiting anyway"
        ),
    }
}
