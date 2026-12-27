    use ferryx_hub_engine::supervisor::reference_docs::*;

    fn doc(path: &str, description: &str, body: &str) -> ReferenceDoc {
        ReferenceDoc {
            path: path.to_owned(),
            agent: "a1".to_owned(),
            description: description.to_owned(),
            body_sha256: ferryx_hub_engine::usage::sha256_hex(body),
            keywords: keywords(&format!("{path} {description} {body}")),
        }
    }

    #[test]
    fn keywords_are_distinct_lowercase_tokens_of_any_script() {
        assert_eq!(
            keywords("Maho-mac build, BUILD on maho-mac; a 빌드 호스트"),
            ["maho", "mac", "build", "on", "빌드", "호스트"]
        );
    }

    #[tokio::test]
    async fn an_unchanged_doc_is_not_rewritten_and_a_changed_one_is() {
        let pool = ferryx_hub_engine::storage::memory().await.unwrap();
        let first = [
            doc("agents/a1/repo/notes/x.md", "x", "one"),
            doc("agents/a1/repo/notes/y.md", "y", "two"),
        ];
        assert_eq!(
            index_reference_docs(&pool, &first).await.unwrap(),
            IndexReport {
                indexed: 2,
                unchanged: 0
            }
        );
        assert_eq!(
            index_reference_docs(&pool, &first).await.unwrap(),
            IndexReport {
                indexed: 0,
                unchanged: 2
            }
        );
        let changed = [
            doc("agents/a1/repo/notes/x.md", "x", "one changed"),
            first[1].clone(),
        ];
        assert_eq!(
            index_reference_docs(&pool, &changed).await.unwrap(),
            IndexReport {
                indexed: 1,
                unchanged: 1
            }
        );
        let stored: String =
            sqlx::query_scalar("SELECT body_sha256 FROM supervisor_reference_docs WHERE path = ?")
                .bind("agents/a1/repo/notes/x.md")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(stored, ferryx_hub_engine::usage::sha256_hex("one changed"));
    }

    #[tokio::test]
    async fn search_ranks_by_shared_tokens_and_drops_rows_sharing_none() {
        let pool = ferryx_hub_engine::storage::memory().await.unwrap();
        let docs = [
            doc(
                "agents/a1/repo/notes/ferryx/build-host.md",
                "Ferryx builds run on maho-mac",
                "cargo only on maho-mac",
            ),
            doc(
                "agents/a1/repo/notes/ferryx/mobile.md",
                "Mobile build notes",
                "xcode archive",
            ),
            doc("agents/a1/repo/reference/cooking.md", "Recipes", "pasta"),
        ];
        index_reference_docs(&pool, &docs).await.unwrap();
        let hits = search_reference(&pool, "maho-mac build", 10).await.unwrap();
        let paths: Vec<_> = hits
            .iter()
            .map(|hit| (hit.path.as_str(), hit.score))
            .collect();
        assert_eq!(
            paths,
            [
                ("agents/a1/repo/notes/ferryx/build-host.md", 3),
                ("agents/a1/repo/notes/ferryx/mobile.md", 1)
            ]
        );
        assert_eq!(hits[0].description, "Ferryx builds run on maho-mac");
        assert_eq!(
            search_reference(&pool, "maho-mac build", 1)
                .await
                .unwrap()
                .len(),
            1
        );
        assert!(search_reference(&pool, "?", 10).await.unwrap().is_empty());
    }
