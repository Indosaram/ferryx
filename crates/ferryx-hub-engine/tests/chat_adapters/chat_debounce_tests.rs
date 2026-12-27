    use ferryx_hub_engine::chat::debounce::*;

    #[test]
    fn a_burst_coalesces_and_an_active_turn_is_steered() {
        let mut debounce = Debounce::default();
        debounce.push(0, "C1", "hello");
        debounce.push(100, "C1", "world");
        assert!(debounce.due(699).is_empty());
        let flushed = debounce.due(700);
        assert_eq!(flushed, vec![("C1".into(), "hello\nworld".into())]);
        assert!(matches!(route(true, "hello\nworld"), Routed::Steer(_)));
        assert!(matches!(route(false, "hello"), Routed::Turn(_)));
    }
