use cosmic::iced::{Subscription, stream};
use cosmic_settings_varlink_client::power::{CosmicPowerProxy, Ups};
use futures::{SinkExt, StreamExt};
use std::{pin::pin, time::Duration};

pub fn ups_subscription() -> Subscription<Option<Ups>> {
    Subscription::run(|| {
        stream::channel(1, async |mut output| {
            loop {
                if let Ok(mut conn) = cosmic_settings_varlink_client::connect().await
                    && let Ok(replies) = conn.recv_ups_state().await
                {
                    let mut replies = pin!(replies);
                    while let Some(Ok(reply)) = replies.next().await {
                        _ = output.send(reply.ups).await;
                    }
                    _ = output.send(None).await;
                }
                tokio::time::sleep(Duration::from_secs(3)).await;
            }
        })
    })
}
