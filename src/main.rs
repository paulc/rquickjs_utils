use std::sync::atomic::{AtomicBool, Ordering};

use rquickjs_utils::date::register_date;
use rquickjs_utils::fetch::register_fetch;
use rquickjs_utils::repl::repl_rl;
use rquickjs_utils::run::{call_fn, get_script, run_module, run_script, set_resolve_promise};
use rquickjs_utils::utils::{json_to_value, log_v, register_fns};

#[cfg(feature = "mqtt")]
use rquickjs_utils::channel::{register_mpsc_rx, register_mpsc_rx_cb, register_mpsc_tx};
#[cfg(feature = "mqtt")]
use rquickjs_utils::mqtt_task::{MqttConfig, MqttTask};
#[cfg(feature = "mqtt")]
use rquickjs_utils::mqtt_types::{register_mqtt, MqttCommand, MqttEvent};
#[cfg(feature = "mqtt")]
use tokio::sync::mpsc;

use argh::FromArgs;

use rquickjs::{AsyncContext, AsyncRuntime};

use tokio::signal::ctrl_c;

#[derive(FromArgs, Clone)]
/// CLI Args
struct CliArgs {
    #[argh(option)]
    /// QJS script
    script: Vec<String>,
    #[argh(option)]
    /// QJS module
    module: Vec<String>,
    #[argh(switch)]
    /// JS REPL
    repl: bool,
    #[argh(option)]
    /// call JS
    call: Vec<String>,
    #[argh(option)]
    /// call args
    arg: Vec<String>,
    #[argh(switch)]
    /// resolve top-level promises in repp
    resolve_promise: bool,

    // Optional mqtt args
    #[cfg(feature = "mqtt")]
    #[argh(switch)]
    /// enable MQTT
    mqtt: bool,
    #[cfg(feature = "mqtt")]
    #[argh(option, default = "\"127.0.0.1\".into()")]
    /// mqtt broker address (default: 127.0.0.1)
    address: String,
    #[cfg(feature = "mqtt")]
    #[argh(option, default = "1883")]
    /// mqtt broker port (default: 1883)
    port: u16,
    #[cfg(feature = "mqtt")]
    #[argh(option)]
    /// mqtt username
    username: Option<String>,
    #[cfg(feature = "mqtt")]
    #[argh(option)]
    /// mqtt password
    password: Option<String>,
    #[cfg(feature = "mqtt")]
    #[argh(option)]
    /// mqtt client-id
    client_id: Option<String>,
    #[cfg(feature = "mqtt")]
    #[argh(switch)]
    /// use callback mqtt_rx api (mqtt_rx_cb)
    cb: bool,
}

static USER_EXIT: AtomicBool = AtomicBool::new(false);

#[cfg(feature = "mqtt")]
async fn start_mqtt(
    args: CliArgs,
) -> anyhow::Result<(
    mpsc::UnboundedSender<MqttCommand>,
    mpsc::UnboundedReceiver<MqttEvent>,
)> {
    // Create MQTT configuration
    let config = MqttConfig {
        broker_addr: args.address,
        broker_port: args.port,
        client_id: args
            .client_id
            .unwrap_or(format!("mqtt_client_{}", uuid::Uuid::new_v4())),
        username: args.username,
        password: args.password,
        ..Default::default()
    };
    // Start the MQTT task and return Sender/Receiver
    MqttTask::new(config)
        .start()
        .await
        .map_err(|e| anyhow::anyhow!("MqttTask: {e}"))
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // Get CLI args
    let args: CliArgs = argh::from_env();

    // Check that we have something to do
    if args.script.is_empty() && args.module.is_empty() && args.call.is_empty() && !args.repl {
        let name = std::env::args().next().unwrap_or("-".into());
        CliArgs::from_args(&[&name], &["--help"]).map_err(|exit| anyhow::anyhow!(exit.output))?;
    }

    // Start task waiting for Ctrl-C
    tokio::spawn(async move {
        ctrl_c().await.expect("Error listening for Ctrl-C");
        eprintln!("[+] User Exit",);
        USER_EXIT.store(true, Ordering::Relaxed);
    });

    // Start MQTT connection if mqtt feature & cli option enabled
    #[cfg(feature = "mqtt")]
    let mqtt_chans = if args.mqtt {
        Some(start_mqtt(args.clone()).await?)
    } else {
        None
    };

    let rt = AsyncRuntime::new()?;
    let ctx = AsyncContext::full(&rt).await?;

    // Set interrupt handler - this only seems to be called on ctx.eval() so not actually useful
    rt.set_interrupt_handler(Some(Box::new(|| USER_EXIT.load(Ordering::Relaxed))))
        .await;

    // Create
    ctx.async_with(async |ctx| {
        register_fns(&ctx)?;
        register_date(&ctx)?;
        register_fetch(&ctx)?;
        #[cfg(feature = "mqtt")]
        {
            // Register MQTT objects if cli option enabled
            if let Some((command_tx, event_rx)) = mqtt_chans {
                register_mqtt(&ctx)?;
                register_mpsc_tx(ctx.clone(), command_tx, "mqtt_tx")?;
                if args.cb {
                    register_mpsc_rx_cb(ctx.clone(), event_rx, "mqtt_rx_cb")?;
                } else {
                    register_mpsc_rx(ctx.clone(), event_rx, "mqtt_rx")?;
                }
            }
        }

        set_resolve_promise(&ctx, args.resolve_promise)?;

        // Run modules
        for module in args.module {
            run_module(ctx.clone(), get_script(&module)?).await?;
        }

        // Run scripts
        for script in args.script {
            run_script(ctx.clone(), get_script(&script)?).await?;
        }

        // Run REPL
        if args.repl {
            repl_rl(ctx.clone()).await?;
        }

        // Call JS
        for (f, a) in args
            .call
            .iter()
            .zip(args.arg.iter().chain(std::iter::repeat(&("".to_string()))))
        {
            // Call fn - resolves promise if needed (__resolve_promise = true)
            let r = if a.is_empty() {
                call_fn(ctx.clone(), &f, ((),)).await?
            } else {
                call_fn(ctx.clone(), &f, (json_to_value(ctx.clone(), a)?,)).await?
            };
            eprintln!("[+] Call: {f}({a}) => {}", log_v(&r, false, 0));
        }

        Ok::<(), anyhow::Error>(())
    })
    .await?;

    eprintln!("[+] Tasks Pending: {:?}", rt.is_job_pending().await);

    // Complete pending tasks - use rt.execute_pending_job() rather than rt.idle() to allow
    // USER_EXIT to interrupt
    while rt.is_job_pending().await && !USER_EXIT.load(Ordering::Relaxed) {
        rt.execute_pending_job()
            .await
            .map_err(|_| anyhow::anyhow!("JS Runtime Error"))?;
        // Make sure we yield (possibly not necessary)
        tokio::task::yield_now().await;
    }

    Ok(())
}
