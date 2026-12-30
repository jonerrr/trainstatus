use backend::alerts::store::Alerts;
use backend::app::LocalApplication;
use backend::config::MapAssetsConfig;
use backend::network::{catalog::CatalogReader, index::NetworkIndex, store::Network};
use backend::operations::{ingestor::OperationsIngestor, live::LiveSnapshots};
use backend::storage::store::Storage;
use backend::utils::clock::Clock;

#[derive(Clone)]
pub struct TestOwners {
    pub storage: Storage,
    pub live_snapshots: LiveSnapshots,
    pub ingestor: OperationsIngestor,
    pub alerts: Alerts,
    pub network: Network,
    pub catalog: CatalogReader,
}

pub fn test_owners(storage: Storage, clock: Clock) -> TestOwners {
    let index = NetworkIndex::new();
    let live_snapshots = LiveSnapshots::default();
    let catalog = CatalogReader::new(index.clone());
    let network = Network::new(
        storage.clone(),
        index.clone(),
        clock.clone(),
        backend::api::dto::catalog::encode,
    )
    .expect("network owner");
    let ingestor = OperationsIngestor::new(
        storage.clone(),
        live_snapshots.clone(),
        index.clone(),
        clock.clone(),
        None,
    )
    .expect("operations ingestor");
    let alerts = Alerts::new(storage.clone(), index, clock).expect("alerts owner");
    TestOwners {
        storage,
        ingestor,
        alerts,
        network,
        catalog,
        live_snapshots,
    }
}

pub fn local_application(storage: Storage) -> LocalApplication {
    LocalApplication::open(storage, Clock::System, MapAssetsConfig::default(), None)
        .expect("local application")
}
