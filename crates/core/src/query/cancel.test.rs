use super::*;
use crate::{Collection, ExecuteError, Query, Settings};

#[test]
fn explicit_cancellation_reaches_every_clone() {
    let source = CancelSource::new();
    let token = source.token();
    assert!(token.check().is_ok());
    source.clone().cancel();
    source.cancel();
    assert!(source.is_cancelled());
    assert_eq!(token.clone().check(), Err(Error::Cancelled));
    assert!(CancelToken::none().check().is_ok());
    assert!(CancelSource::new().token().check().is_ok());
}

#[test]
fn resident_cancellation_preserves_callback_errors() {
    let rows = vec![1; 1000];
    let col = Collection::build(
        &rows,
        Settings {
            fields: vec![crate::Path::default()],
            auto_fts: false,
            ..Default::default()
        },
    )
    .unwrap();
    for filter in ["@root = 1", "missing = 1"] {
        let source = CancelSource::new();
        source.cancel();
        let q = Query::parse(filter).unwrap();
        let result = col
            .query(&q)
            .cancel(&source.token())
            .try_for_each(|_| -> Result<(), ()> { panic!() });
        assert!(matches!(result, Err(ExecuteError::Query(Error::Cancelled))));
    }
    for fail in [true, false] {
        let source = CancelSource::new();
        let mut hits = 0;
        let result = col
            .query(&Query::default())
            .cancel(&source.token())
            .try_diagnostics(|_| {
                hits += 1;
                source.cancel();
                if fail { Err(42) } else { Ok(()) }
            });
        assert_eq!(hits, 1);
        assert!(matches!(
            (fail, result),
            (true, Err(ExecuteError::Callback(42)))
                | (false, Err(ExecuteError::Query(Error::Cancelled)))
        ));
    }
}

#[cfg(feature = "file-ingestion")]
#[test]
fn waiters_observe_current_and_concurrent_cancellation() {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let source = CancelSource::new();
            let token = source.token();
            let waiter = tokio::spawn(async move { token.cancelled().await });
            tokio::task::yield_now().await;
            source.cancel();
            waiter.await.unwrap();
            source.token().cancelled().await;
        });
}
