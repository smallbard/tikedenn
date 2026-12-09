use rusqlite::Connection;

pub fn init_app_schema(conn: &Connection) -> anyhow::Result<()> {
    conn.execute_batch(
        r#"
        PRAGMA journal_mode = WAL;
        PRAGMA foreign_keys = ON;

        CREATE TABLE IF NOT EXISTS users (
            id         INTEGER PRIMARY KEY,
            username   TEXT NOT NULL UNIQUE COLLATE NOCASE,
            email      TEXT NOT NULL UNIQUE COLLATE NOCASE,
            pass_hash  TEXT NOT NULL,
            is_admin   INTEGER NOT NULL DEFAULT 0,
            created_at TEXT NOT NULL DEFAULT (datetime('now'))
        );

        -- Un projet regroupe des tâches et référence un dépôt git.
        -- Partagé entre TOUS les utilisateurs (pas de user_id) ; le nom est
        -- unique globalement. Le token git (dépôt privé en https, pour le
        -- clone lors du diff branche) est stocké dans `project_tokens`,
        -- lié au couple (projet, utilisateur) : chacun son propre token.
        CREATE TABLE IF NOT EXISTS projects (
            id         INTEGER PRIMARY KEY,
            name       TEXT NOT NULL,
            git_repo   TEXT NOT NULL DEFAULT '',
            created_at TEXT NOT NULL DEFAULT (datetime('now')),
            UNIQUE (name)
        );

        -- Token git par couple (projet, utilisateur) — voir commentaire
        -- de la table `projects`.
        CREATE TABLE IF NOT EXISTS project_tokens (
            project_id INTEGER NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
            user_id    INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
            token      TEXT NOT NULL,
            PRIMARY KEY (project_id, user_id)
        );

        -- Tâches du tableau kanban : draft → todo → progress → review → deploy → done.
        -- `branch` : branche git optionnelle (différentielle vs main, page /tasks/{id}/diff).
        CREATE TABLE IF NOT EXISTS tasks (
            id          INTEGER PRIMARY KEY,
            user_id     INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
            project_id  INTEGER REFERENCES projects(id) ON DELETE SET NULL,
            status      TEXT NOT NULL DEFAULT 'draft'
                        CHECK (status IN ('draft','todo','progress','review','deploy','done')),
            branch      TEXT NOT NULL DEFAULT '',
            title       TEXT NOT NULL,
            description TEXT NOT NULL DEFAULT '',
            created_at  TEXT NOT NULL DEFAULT (datetime('now')),
            updated_at  TEXT NOT NULL DEFAULT (datetime('now'))
        );
        CREATE INDEX IF NOT EXISTS idx_tasks_user_status ON tasks(user_id, status);

        -- Pièces jointes (stockées en BLOB dans SQLite).
        CREATE TABLE IF NOT EXISTS files (
            id         INTEGER PRIMARY KEY,
            task_id    INTEGER NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
            name       TEXT NOT NULL,
            size       INTEGER NOT NULL,
            mime       TEXT NOT NULL DEFAULT '',
            data       BLOB NOT NULL,
            created_at TEXT NOT NULL DEFAULT (datetime('now'))
        );
        CREATE INDEX IF NOT EXISTS idx_files_task ON files(task_id);
        "#,
    )?;

    // Migrations versionnées (PRAGMA user_version) : chaque étape ne
    // s'exécute qu'une fois. Ajouter les suivantes en `if version < N`.
    let version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if version < 1 {
        migrate_legacy(conn)?;
        conn.execute_batch("PRAGMA user_version = 1;")?;
    }
    if version < 2 {
        // Les cascades n'étaient pas appliquées (foreign_keys n'était actif
        // que sur une connexion du pool) : purge des lignes orphelines.
        conn.execute_batch(
            r#"
            BEGIN;
            DELETE FROM tasks WHERE user_id NOT IN (SELECT id FROM users);
            UPDATE tasks SET project_id = NULL
                WHERE project_id IS NOT NULL AND project_id NOT IN (SELECT id FROM projects);
            DELETE FROM files WHERE task_id NOT IN (SELECT id FROM tasks);
            DELETE FROM project_tokens
                WHERE project_id NOT IN (SELECT id FROM projects)
                   OR user_id NOT IN (SELECT id FROM users);
            PRAGMA user_version = 2;
            COMMIT;
            "#,
        )?;
    }
    if version < 3 {
        migrate_v3(conn)?;
    }
    if version < 4 {
        // Agent du worker par projet ('' = défaut, claude, pi, none = humains seulement).
        conn.execute_batch(
            "BEGIN;
             ALTER TABLE projects ADD COLUMN agent TEXT NOT NULL DEFAULT '';
             PRAGMA user_version = 4;
             COMMIT;",
        )?;
    }
    if version < 5 {
        // Suspension des agents demandée depuis le tableau (une ligne au plus :
        // présente = agents suspendus).
        conn.execute_batch(
            "BEGIN;
             CREATE TABLE agents_suspension (
                 id INTEGER PRIMARY KEY CHECK (id = 1),
                 suspended_by TEXT NOT NULL,
                 since TEXT NOT NULL DEFAULT (datetime('now'))
             );
             PRAGMA user_version = 5;
             COMMIT;",
        )?;
    }
    if version < 6 {
        // Commentaires de revue rattachés à un élément de l'onglet « Code
        // quality » (fonction complexe, bloc dupliqué) ; '' = commentaire libre.
        conn.execute_batch(
            "BEGIN;
             ALTER TABLE task_log ADD COLUMN anchor TEXT NOT NULL DEFAULT '';
             PRAGMA user_version = 6;
             COMMIT;",
        )?;
    }
    if version < 7 {
        // Commit de la branche relu et approuvé (passage en deploy) : le
        // worker ne déploie que ce commit ; '' hors de l'état deploy.
        conn.execute_batch(
            "BEGIN;
             ALTER TABLE tasks ADD COLUMN approved_sha TEXT NOT NULL DEFAULT '';
             PRAGMA user_version = 7;
             COMMIT;",
        )?;
    }
    if version < 8 {
        migrate_v8(conn)?;
    }
    if version < 9 {
        // Index manquants : recherches inverses des dépendances (cascades,
        // tâches qui attendent une tâche) ; dernier changement d'état d'une
        // tâche (`workflow::STATE_SEQ_SQL`, calculé pour chaque carte).
        conn.execute_batch(
            "BEGIN;
             CREATE INDEX IF NOT EXISTS idx_task_deps_depends_on ON task_deps(depends_on);
             CREATE INDEX IF NOT EXISTS idx_task_log_task_kind ON task_log(task_id, kind, id);
             PRAGMA user_version = 9;
             COMMIT;",
        )?;
    }
    if version < 10 {
        migrate_v10(conn)?;
    }
    Ok(())
}

/// v10 — spec-driven :
/// - `tasks.kind` (implement, specify, plan, breakdown) et `tasks.spec_ref`
///   (dossier de la spec dans le dépôt du projet, qui reste la source de
///   vérité : la base n'en garde que la référence) ;
/// - `tasks.awaiting_answer` : question bloquante d'un agent en attente
///   d'une réponse humaine ;
/// - `projects.spec_dir` : dossier des specs du dépôt ('' = `specs`) ;
/// - journal : types `question` et `answer` (la contrainte CHECK impose de
///   reconstruire `task_log`).
fn migrate_v10(conn: &Connection) -> anyhow::Result<()> {
    // Colonnes ajoutées seulement si absentes : la migration peut être
    // rejouée (base restaurée avec un `user_version` antérieur).
    let mut columns = String::new();
    for (table, column, ddl) in [
        (
            "tasks",
            "kind",
            "ALTER TABLE tasks ADD COLUMN kind TEXT NOT NULL DEFAULT 'implement'
                 CHECK (kind IN ('implement','specify','plan','breakdown'));",
        ),
        ("tasks", "spec_ref", "ALTER TABLE tasks ADD COLUMN spec_ref TEXT NOT NULL DEFAULT '';"),
        ("tasks", "awaiting_answer", "ALTER TABLE tasks ADD COLUMN awaiting_answer INTEGER NOT NULL DEFAULT 0;"),
        ("projects", "spec_dir", "ALTER TABLE projects ADD COLUMN spec_dir TEXT NOT NULL DEFAULT '';"),
    ] {
        if !has_column(conn, table, column)? {
            columns.push_str(ddl);
            columns.push('\n');
        }
    }
    conn.execute_batch(&format!(
        r#"
        PRAGMA foreign_keys = OFF;
        BEGIN;
        {columns}
        CREATE TABLE task_log_new (
            id         INTEGER PRIMARY KEY,
            task_id    INTEGER NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
            user_id    INTEGER REFERENCES users(id) ON DELETE SET NULL,
            author     TEXT NOT NULL,
            agent      TEXT NOT NULL DEFAULT '',
            kind       TEXT NOT NULL
                       CHECK (kind IN ('comment','report','review','move','claim','deploy','question','answer')),
            body       TEXT NOT NULL DEFAULT '',
            created_at TEXT NOT NULL DEFAULT (datetime('now')),
            anchor     TEXT NOT NULL DEFAULT ''
        );
        INSERT INTO task_log_new (id, task_id, user_id, author, agent, kind, body, created_at, anchor)
            SELECT id, task_id, user_id, author, agent, kind, body, created_at, anchor FROM task_log;
        DROP TABLE task_log;
        ALTER TABLE task_log_new RENAME TO task_log;
        CREATE INDEX idx_task_log_task ON task_log(task_id, id);
        CREATE INDEX idx_task_log_task_kind ON task_log(task_id, kind, id);
        CREATE INDEX IF NOT EXISTS idx_tasks_spec ON tasks(project_id, spec_ref);
        PRAGMA user_version = 10;
        COMMIT;
        PRAGMA foreign_keys = ON;
        "#,
    ))?;
    Ok(())
}

/// v8 — sessions côté serveur :
/// - `users.id` passe en AUTOINCREMENT : l'id d'un compte supprimé n'est
///   jamais réattribué (un cookie, un token ou une ligne orpheline ne peut
///   pas désigner un autre compte) ;
/// - table `sessions` : le cookie de session porte un jeton aléatoire dont
///   seul le SHA-256 est stocké, avec une date d'expiration ; supprimer la
///   ligne révoque la session (déconnexion, nouveau mot de passe, compte
///   supprimé par cascade).
fn migrate_v8(conn: &Connection) -> anyhow::Result<()> {
    conn.execute_batch(
        r#"
        PRAGMA foreign_keys = OFF;
        BEGIN;
        CREATE TABLE users_new (
            id         INTEGER PRIMARY KEY AUTOINCREMENT,
            username   TEXT NOT NULL UNIQUE COLLATE NOCASE,
            email      TEXT NOT NULL UNIQUE COLLATE NOCASE,
            pass_hash  TEXT NOT NULL,
            is_admin   INTEGER NOT NULL DEFAULT 0,
            created_at TEXT NOT NULL DEFAULT (datetime('now'))
        );
        INSERT INTO users_new (id, username, email, pass_hash, is_admin, created_at)
            SELECT id, username, email, pass_hash, is_admin, created_at FROM users;
        DROP TABLE users;
        ALTER TABLE users_new RENAME TO users;

        CREATE TABLE sessions (
            token_hash TEXT PRIMARY KEY,
            user_id    INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
            created_at TEXT NOT NULL DEFAULT (datetime('now')),
            expires_at TEXT NOT NULL
        );
        CREATE INDEX idx_sessions_user ON sessions(user_id);
        PRAGMA user_version = 8;
        COMMIT;
        PRAGMA foreign_keys = ON;
        "#,
    )?;
    Ok(())
}

/// v3 — tableau partagé et travail des agents :
/// - `tasks.user_id` devient le créateur (nullable, SET NULL : supprimer un
///   compte ne supprime plus les tâches du tableau commun) ; nouvelles
///   colonnes critères d'acceptation, priorité et prise en charge (bail) ;
/// - `projects` : branche de base et nom de publication (`publish <nom>`) ;
/// - dépendances entre tâches, journal des tâches, tokens d'API.
///
/// Le schéma de base (CREATE TABLE IF NOT EXISTS plus haut) reste celui de la
/// v2 : les évolutions ultérieures passent toutes par les migrations.
fn migrate_v3(conn: &Connection) -> anyhow::Result<()> {
    conn.execute_batch(
        r#"
        PRAGMA foreign_keys = OFF;
        BEGIN;
        CREATE TABLE tasks_new (
            id            INTEGER PRIMARY KEY,
            user_id       INTEGER REFERENCES users(id) ON DELETE SET NULL,
            project_id    INTEGER REFERENCES projects(id) ON DELETE SET NULL,
            status        TEXT NOT NULL DEFAULT 'draft'
                          CHECK (status IN ('draft','todo','progress','review','deploy','done')),
            priority      INTEGER NOT NULL DEFAULT 1 CHECK (priority BETWEEN 0 AND 3),
            branch        TEXT NOT NULL DEFAULT '',
            title         TEXT NOT NULL,
            description   TEXT NOT NULL DEFAULT '',
            acceptance    TEXT NOT NULL DEFAULT '',
            claimed_by    TEXT NOT NULL DEFAULT '',
            claimed_until TEXT,
            created_at    TEXT NOT NULL DEFAULT (datetime('now')),
            updated_at    TEXT NOT NULL DEFAULT (datetime('now'))
        );
        INSERT INTO tasks_new (id, user_id, project_id, status, branch, title, description, created_at, updated_at)
            SELECT id, user_id, project_id, status, branch, title, description, created_at, updated_at FROM tasks;
        DROP TABLE tasks;
        ALTER TABLE tasks_new RENAME TO tasks;
        CREATE INDEX idx_tasks_status ON tasks(status, priority);

        ALTER TABLE projects ADD COLUMN default_branch TEXT NOT NULL DEFAULT '';
        ALTER TABLE projects ADD COLUMN publish_name TEXT NOT NULL DEFAULT '';

        -- task_id est bloquée tant que depends_on n'est pas terminée.
        CREATE TABLE task_deps (
            task_id    INTEGER NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
            depends_on INTEGER NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
            PRIMARY KEY (task_id, depends_on),
            CHECK (task_id != depends_on)
        );

        -- Journal d'une tâche : commentaires, rapports d'agents, revues,
        -- changements d'état, prises en charge, logs de déploiement.
        -- `agent` : nom du token si l'entrée vient de l'API ('' = humain via l'UI).
        CREATE TABLE task_log (
            id         INTEGER PRIMARY KEY,
            task_id    INTEGER NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
            user_id    INTEGER REFERENCES users(id) ON DELETE SET NULL,
            author     TEXT NOT NULL,
            agent      TEXT NOT NULL DEFAULT '',
            kind       TEXT NOT NULL
                       CHECK (kind IN ('comment','report','review','move','claim','deploy')),
            body       TEXT NOT NULL DEFAULT '',
            created_at TEXT NOT NULL DEFAULT (datetime('now'))
        );
        CREATE INDEX idx_task_log_task ON task_log(task_id, id);

        -- Tokens d'API des agents : seul le SHA-256 du token est stocké.
        CREATE TABLE api_tokens (
            id           INTEGER PRIMARY KEY,
            user_id      INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
            name         TEXT NOT NULL,
            token_hash   TEXT NOT NULL UNIQUE,
            scope        TEXT NOT NULL DEFAULT 'write' CHECK (scope IN ('read','write')),
            created_at   TEXT NOT NULL DEFAULT (datetime('now')),
            last_used_at TEXT,
            UNIQUE (user_id, name)
        );
        PRAGMA user_version = 3;
        COMMIT;
        PRAGMA foreign_keys = ON;
        "#,
    )?;
    Ok(())
}

/// Migrations historiques (schémas antérieurs à `user_version`), détectées
/// d'après le schéma existant. Sans effet sur une base neuve ou à jour.
fn migrate_legacy(conn: &Connection) -> anyhow::Result<()> {
    // Migration légère : ajouter is_admin aux schémas locaux antérieurs.
    if !has_column(conn, "users", "is_admin")? {
        conn.execute("ALTER TABLE users ADD COLUMN is_admin INTEGER NOT NULL DEFAULT 0", [])?;
    }

    // Migration : schémas antérieurs ont une CHECK restreinte à
    // draft/todo/progress/done (pas de 'review' ni 'deploy'). Le CREATE TABLE
    // IF NOT EXISTS ne peut pas la mettre à jour : on reconstruit la table
    // (copie des données) si la contrainte est ancienne.
    if !table_sql(conn, "tasks")?.contains("'review'") {
        conn.execute_batch(
            r#"
            PRAGMA foreign_keys = OFF;
            BEGIN;
            CREATE TABLE tasks_new (
                id          INTEGER PRIMARY KEY,
                user_id     INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
                project_id  INTEGER REFERENCES projects(id) ON DELETE SET NULL,
                status      TEXT NOT NULL DEFAULT 'draft'
                            CHECK (status IN ('draft','todo','progress','review','deploy','done')),
                branch      TEXT NOT NULL DEFAULT '',
                title       TEXT NOT NULL,
                description TEXT NOT NULL DEFAULT '',
                created_at  TEXT NOT NULL DEFAULT (datetime('now')),
                updated_at  TEXT NOT NULL DEFAULT (datetime('now'))
            );
            -- L'ancienne table peut ne pas avoir `branch` : liste explicite.
            INSERT INTO tasks_new (id, user_id, project_id, status, title, description, created_at, updated_at)
            SELECT id, user_id, project_id, status, title, description, created_at, updated_at FROM tasks;
            DROP TABLE tasks;
            ALTER TABLE tasks_new RENAME TO tasks;
            CREATE INDEX idx_tasks_user_status ON tasks(user_id, status);
            COMMIT;
            PRAGMA foreign_keys = ON;
            "#,
        )?;
    }

    // Migration : schémas antérieurs à la colonne `branch` (branche git
    // optionnelle liée à la tâche).
    if !has_column(conn, "tasks", "branch")? {
        conn.execute("ALTER TABLE tasks ADD COLUMN branch TEXT NOT NULL DEFAULT ''", [])?;
    }

    // Migration : schémas (par utilisateur, avec `user_id`) antérieurs à la
    // colonne `projects.git_token`, que la migration suivante recopie.
    // Uniquement pour ces schémas : le schéma actuel n'a plus `git_token`.
    let old_projects = has_column(conn, "projects", "user_id")?;
    if old_projects && !has_column(conn, "projects", "git_token")? {
        conn.execute(
            "ALTER TABLE projects ADD COLUMN git_token TEXT NOT NULL DEFAULT ''",
            [],
        )?;
    }

    // Migration : les schémas antérieurs donnaient aux projets un `user_id`
    // (un projet par utilisateur). Les projets sont maintenant partagés par
    // tous : on reconstruit la table sans `user_id`. En cas de doublons de
    // nom entre utilisateurs, on garde le projet de plus petit id et on
    // redirige vers lui les tâches qui référençaient le doublon éliminé.
    if old_projects {
        conn.execute_batch(
            r#"
            PRAGMA foreign_keys = OFF;
            BEGIN;
            CREATE TABLE projects_new (
                id         INTEGER PRIMARY KEY,
                name       TEXT NOT NULL,
                git_repo   TEXT NOT NULL DEFAULT '',
                git_token  TEXT NOT NULL DEFAULT '',
                created_at TEXT NOT NULL DEFAULT (datetime('now')),
                UNIQUE (name)
            );
            -- Tâches qui référençaient un doublon : redirection vers le survivant.
            UPDATE tasks SET project_id = (
                SELECT MIN(p.id) FROM projects p WHERE p.name = (
                    SELECT p2.name FROM projects p2 WHERE p2.id = tasks.project_id
                )
            );
            INSERT INTO projects_new (id, name, git_repo, git_token, created_at)
            SELECT p.id, p.name, p.git_repo, p.git_token, p.created_at
            FROM projects p
            WHERE p.id = (SELECT MIN(p2.id) FROM projects p2 WHERE p2.name = p.name);
            DROP TABLE projects;
            ALTER TABLE projects_new RENAME TO projects;
            COMMIT;
            PRAGMA foreign_keys = ON;
            "#,
        )?;
    }

    // Migration : les schémas antérieurs à `project_tokens` stockaient un
    // `git_token` dans la table projects (un token par projet). Les tokens
    // sont maintenant liés au couple (projet, utilisateur) : les tokens
    // existants non vides sont associés à l'unique (plus ancien) utilisateur
    // de la BDD, puis la colonne est retirée de `projects`.
    if has_column(conn, "projects", "git_token")? {
        let users_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM users", [], |r| r.get(0))
            .unwrap_or(0);
        let move_tokens = if users_count > 0 {
            "INSERT OR IGNORE INTO project_tokens (project_id, user_id, token)
             SELECT p.id, (SELECT u.id FROM users u ORDER BY u.id LIMIT 1), p.git_token
             FROM projects p WHERE p.git_token != '';"
        } else {
            ""
        };
        conn.execute_batch(&format!(
            r#"
            PRAGMA foreign_keys = OFF;
            BEGIN;
            CREATE TABLE IF NOT EXISTS project_tokens (
                project_id INTEGER NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
                user_id    INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
                token      TEXT NOT NULL,
                PRIMARY KEY (project_id, user_id)
            );
            {move_tokens}
            CREATE TABLE projects_new (
                id         INTEGER PRIMARY KEY,
                name       TEXT NOT NULL,
                git_repo   TEXT NOT NULL DEFAULT '',
                created_at TEXT NOT NULL DEFAULT (datetime('now')),
                UNIQUE (name)
            );
            INSERT INTO projects_new (id, name, git_repo, created_at)
            SELECT id, name, git_repo, created_at FROM projects;
            DROP TABLE projects;
            ALTER TABLE projects_new RENAME TO projects;
            COMMIT;
            PRAGMA foreign_keys = ON;
            "#,
        ))?;
    }
    Ok(())
}

/// La table `table` a-t-elle la colonne `col` ?
fn has_column(conn: &Connection, table: &str, col: &str) -> rusqlite::Result<bool> {
    let mut st = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let names = st.query_map([], |r| r.get::<_, String>(1))?;
    for n in names {
        if n? == col {
            return Ok(true);
        }
    }
    Ok(false)
}

/// DDL (`CREATE TABLE …`) de la table `table`, vide si elle n'existe pas.
fn table_sql(conn: &Connection, table: &str) -> rusqlite::Result<String> {
    match conn.query_row(
        "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = ?1",
        [table],
        |r| r.get(0),
    ) {
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(String::new()),
        r => r,
    }
}

/// Exécute `f` dans une transaction (BEGIN IMMEDIATE : le verrou d'écriture
/// est pris d'emblée, les lectures de validation restent donc cohérentes
/// avec les écritures qui suivent), validée si `f` réussit, annulée sinon.
/// Déjà dans une transaction (appel imbriqué), `f` s'exécute simplement
/// dans celle-ci.
pub fn atomic<T, E: From<rusqlite::Error>>(
    conn: &Connection,
    f: impl FnOnce(&Connection) -> Result<T, E>,
) -> Result<T, E> {
    if !conn.is_autocommit() {
        return f(conn);
    }
    let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
    let out = f(&tx)?;
    tx.commit()?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn atomic_rolls_back_on_error_and_nests() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE t (x INTEGER PRIMARY KEY);").unwrap();
        let count = |c: &Connection| -> i64 { c.query_row("SELECT count(*) FROM t", [], |r| r.get(0)).unwrap() };
        let r: rusqlite::Result<()> = atomic(&conn, |c| {
            c.execute("INSERT INTO t VALUES (1)", [])?;
            c.execute("INSERT INTO t VALUES (1)", [])?; // clé primaire violée
            Ok(())
        });
        assert!(r.is_err());
        assert_eq!(count(&conn), 0);
        assert!(conn.is_autocommit());
        // Imbriqué : l'échec interne annule aussi l'écriture externe.
        let r: rusqlite::Result<()> = atomic(&conn, |c| {
            c.execute("INSERT INTO t VALUES (2)", [])?;
            atomic(c, |c| c.execute("INSERT INTO t VALUES (2)", []).map(|_| ()))
        });
        assert!(r.is_err());
        assert_eq!(count(&conn), 0);
        atomic(&conn, |c| c.execute("INSERT INTO t VALUES (3)", []).map(|_| ())).unwrap();
        assert_eq!(count(&conn), 1);
    }

    fn version(conn: &Connection) -> i64 {
        conn.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap()
    }

    #[test]
    fn fresh_schema_is_stable_across_restarts() {
        let conn = Connection::open_in_memory().unwrap();
        init_app_schema(&conn).unwrap();
        let ddl = table_sql(&conn, "projects").unwrap();
        init_app_schema(&conn).unwrap();
        assert_eq!(version(&conn), 10);
        assert_eq!(table_sql(&conn, "projects").unwrap(), ddl);
        assert!(!has_column(&conn, "projects", "git_token").unwrap());
    }

    #[test]
    fn legacy_per_user_projects_are_merged() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE users (id INTEGER PRIMARY KEY, username TEXT NOT NULL UNIQUE,
                                 email TEXT NOT NULL UNIQUE, pass_hash TEXT NOT NULL,
                                 created_at TEXT NOT NULL DEFAULT (datetime('now')));
             CREATE TABLE projects (id INTEGER PRIMARY KEY, user_id INTEGER NOT NULL,
                                    name TEXT NOT NULL, git_repo TEXT NOT NULL DEFAULT '',
                                    created_at TEXT NOT NULL DEFAULT (datetime('now')));
             CREATE TABLE tasks (id INTEGER PRIMARY KEY, user_id INTEGER NOT NULL,
                                 project_id INTEGER, status TEXT NOT NULL DEFAULT 'draft'
                                     CHECK (status IN ('draft','todo','progress','done')),
                                 title TEXT NOT NULL, description TEXT NOT NULL DEFAULT '',
                                 created_at TEXT NOT NULL DEFAULT (datetime('now')),
                                 updated_at TEXT NOT NULL DEFAULT (datetime('now')));
             INSERT INTO users (username, email, pass_hash) VALUES ('a', 'a@x', 'h'), ('b', 'b@x', 'h');
             INSERT INTO projects (user_id, name) VALUES (1, 'P'), (2, 'P'), (2, 'Q');
             INSERT INTO tasks (user_id, project_id, title) VALUES (1, 1, 't1'), (2, 2, 't2'), (2, 3, 't3'), (9, 1, 'orphan');",
        )
        .unwrap();
        init_app_schema(&conn).unwrap();
        assert_eq!(version(&conn), 10);
        assert!(has_column(&conn, "users", "is_admin").unwrap());
        assert!(has_column(&conn, "tasks", "branch").unwrap());
        assert!(table_sql(&conn, "tasks").unwrap().contains("'review'"));
        let projects: Vec<(i64, String)> = conn
            .prepare("SELECT id, name FROM projects ORDER BY id")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(projects, vec![(1, "P".into()), (3, "Q".into())]);
        let tasks: Vec<(i64, Option<i64>)> = conn
            .prepare("SELECT id, project_id FROM tasks ORDER BY id")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        // Doublon « P » redirigé vers le projet 1 ; tâche orpheline purgée.
        assert_eq!(tasks, vec![(1, Some(1)), (2, Some(1)), (3, Some(3))]);
    }

    #[test]
    fn v3_shared_board_keeps_tasks_of_deleted_users() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA foreign_keys = ON;").unwrap();
        init_app_schema(&conn).unwrap();
        assert!(has_column(&conn, "tasks", "claimed_by").unwrap());
        assert!(has_column(&conn, "projects", "publish_name").unwrap());
        conn.execute_batch(
            "INSERT INTO users (username, email, pass_hash) VALUES ('a', 'a@x', 'h');
             INSERT INTO tasks (user_id, title) VALUES (1, 't1'), (1, 't2');
             INSERT INTO task_deps (task_id, depends_on) VALUES (2, 1);
             INSERT INTO task_log (task_id, user_id, author, kind) VALUES (1, 1, 'a', 'comment');
             DELETE FROM users;",
        )
        .unwrap();
        let (tasks, orphans): (i64, i64) = conn
            .query_row("SELECT COUNT(*), COUNT(*) FILTER (WHERE user_id IS NULL) FROM tasks", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        assert_eq!((tasks, orphans), (2, 2));
        conn.execute("DELETE FROM tasks WHERE id = 1", []).unwrap();
        let deps: i64 = conn.query_row("SELECT COUNT(*) FROM task_deps", [], |r| r.get(0)).unwrap();
        assert_eq!(deps, 0);
    }

    #[test]
    fn v8_user_ids_are_never_reused_and_sessions_cascade() {
        // Base en v7 : `users` sans AUTOINCREMENT, des tokens et des tâches.
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA foreign_keys = ON;").unwrap();
        init_app_schema(&conn).unwrap();
        conn.execute_batch(
            "DROP TABLE sessions;
             PRAGMA foreign_keys = OFF;
             CREATE TABLE users_old (id INTEGER PRIMARY KEY, username TEXT NOT NULL UNIQUE COLLATE NOCASE,
                 email TEXT NOT NULL UNIQUE COLLATE NOCASE, pass_hash TEXT NOT NULL,
                 is_admin INTEGER NOT NULL DEFAULT 0, created_at TEXT NOT NULL DEFAULT (datetime('now')));
             DROP TABLE users;
             ALTER TABLE users_old RENAME TO users;
             DELETE FROM sqlite_sequence WHERE name = 'users';
             PRAGMA foreign_keys = ON;
             PRAGMA user_version = 7;
             INSERT INTO users (username, email, pass_hash, is_admin) VALUES ('a', 'a@x', 'h', 1), ('b', 'b@x', 'h', 0);
             INSERT INTO tasks (user_id, title) VALUES (2, 't');
             INSERT INTO api_tokens (user_id, name, token_hash) VALUES (2, 'tok', 'x');",
        )
        .unwrap();
        assert!(!table_sql(&conn, "users").unwrap().contains("AUTOINCREMENT"));
        init_app_schema(&conn).unwrap();
        assert_eq!(version(&conn), 10);
        assert!(table_sql(&conn, "users").unwrap().contains("AUTOINCREMENT"));
        let admin: bool = conn.query_row("SELECT is_admin FROM users WHERE id = 1", [], |r| r.get(0)).unwrap();
        assert!(admin);
        // Les clés étrangères pointent toujours vers la table reconstruite.
        conn.execute("INSERT INTO sessions (token_hash, user_id, expires_at) VALUES ('s', 2, '9999')", [])
            .unwrap();
        conn.execute("DELETE FROM users WHERE id = 2", []).unwrap();
        let left: (i64, i64, Option<i64>) = conn
            .query_row(
                "SELECT (SELECT COUNT(*) FROM sessions), (SELECT COUNT(*) FROM api_tokens),
                        (SELECT user_id FROM tasks)",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(left, (0, 0, None));
        let fk: i64 = conn.query_row("SELECT COUNT(*) FROM pragma_foreign_key_check", [], |r| r.get(0)).unwrap();
        assert_eq!(fk, 0);
        // L'id 2 (le plus grand, supprimé) n'est pas réattribué.
        conn.execute("INSERT INTO users (username, email, pass_hash) VALUES ('c', 'c@x', 'h')", []).unwrap();
        assert_eq!(conn.last_insert_rowid(), 3);
    }

    #[test]
    fn v10_keeps_the_log_and_accepts_questions() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA foreign_keys = ON;").unwrap();
        init_app_schema(&conn).unwrap();
        // Base en v9 : journal sans question/answer, tâches sans kind.
        conn.execute_batch(
            "PRAGMA foreign_keys = OFF;
             DROP TABLE task_log;
             CREATE TABLE task_log (id INTEGER PRIMARY KEY, task_id INTEGER NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
                 user_id INTEGER REFERENCES users(id) ON DELETE SET NULL, author TEXT NOT NULL,
                 agent TEXT NOT NULL DEFAULT '', kind TEXT NOT NULL
                 CHECK (kind IN ('comment','report','review','move','claim','deploy')),
                 body TEXT NOT NULL DEFAULT '', created_at TEXT NOT NULL DEFAULT (datetime('now')),
                 anchor TEXT NOT NULL DEFAULT '');
             ALTER TABLE tasks DROP COLUMN kind;
             DROP INDEX idx_tasks_spec;
             ALTER TABLE tasks DROP COLUMN spec_ref;
             ALTER TABLE tasks DROP COLUMN awaiting_answer;
             ALTER TABLE projects DROP COLUMN spec_dir;
             PRAGMA foreign_keys = ON;
             PRAGMA user_version = 9;
             INSERT INTO users (username, email, pass_hash) VALUES ('a', 'a@x', 'h');
             INSERT INTO tasks (user_id, title) VALUES (1, 't');
             INSERT INTO task_log (task_id, user_id, author, kind, body, anchor) VALUES (1, 1, 'a', 'comment', 'hello', 'x');",
        )
        .unwrap();
        init_app_schema(&conn).unwrap();
        assert_eq!(version(&conn), 10);
        let kept: (String, String, String) = conn
            .query_row("SELECT kind, body, anchor FROM task_log WHERE id = 1", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap();
        assert_eq!(kept, ("comment".into(), "hello".into(), "x".into()));
        conn.execute("INSERT INTO task_log (task_id, author, kind) VALUES (1, 'a', 'question')", []).unwrap();
        let kind: String = conn.query_row("SELECT kind FROM tasks WHERE id = 1", [], |r| r.get(0)).unwrap();
        assert_eq!(kind, "implement");
        assert!(conn.execute("UPDATE tasks SET kind = 'deploy' WHERE id = 1", []).is_err());
        // La cascade de la clé étrangère vise toujours `tasks`.
        conn.execute("DELETE FROM tasks WHERE id = 1", []).unwrap();
        let left: i64 = conn.query_row("SELECT COUNT(*) FROM task_log", [], |r| r.get(0)).unwrap();
        assert_eq!(left, 0);
    }

    #[test]
    fn v9_indexes_serve_reverse_deps_and_state_seq() {
        let conn = Connection::open_in_memory().unwrap();
        init_app_schema(&conn).unwrap();
        // Requêtes littérales, valeurs liées en paramètres (pas de SQL construit par chaînes).
        let plan = |sql: &str| -> String {
            conn.prepare(sql)
                .unwrap()
                .query_map([1_i64], |r| r.get::<_, String>(3))
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap()
                .join("\n")
        };
        let deps = plan("EXPLAIN QUERY PLAN SELECT task_id FROM task_deps WHERE depends_on = ?1");
        assert!(deps.contains("idx_task_deps_depends_on"), "{deps}");
        // Même sous-requête que `workflow::STATE_SEQ_SQL`, la tâche courante en paramètre.
        assert!(crate::workflow::STATE_SEQ_SQL
            .contains("(SELECT MAX(l.id) FROM task_log l WHERE l.task_id = t.id AND l.kind = 'move')"));
        let seq = plan("EXPLAIN QUERY PLAN SELECT MAX(l.id) FROM task_log l WHERE l.task_id = ?1 AND l.kind = 'move'");
        assert!(seq.contains("idx_task_log_task_kind"), "{seq}");
    }
}

