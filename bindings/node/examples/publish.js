// Publishes objects on the track the server subscribes to, through the Node bindings.
// node publish.js <url> <certificate hash> [objects], against `quinn_time_server <addr> <track>`,
// MOQ_NODE the built addon, see bindings/run-examples.sh

const moq = require(process.env.MOQ_NODE ?? "./moq.node");

async function main() {
  const [url, certificateHash, count = "3"] = process.argv.slice(2);
  const session = await moq.connect(url, certificateHash, true);
  const request = await session.nextRequest();
  const publication = await request.accept();
  for (let i = 0; i < Number(count); i++) {
    await publication.sendObject(Buffer.from(`js ${i}`));
    await publication.endGroup();
  }
  await publication.finish();
  console.log(`published ${count} objects on ${request.track}`);
  // sent is not delivered yet
  await new Promise((resolve) => setTimeout(resolve, 500));
}

main().then(
  () => process.exit(0),
  (e) => {
    console.error(e);
    process.exit(1);
  },
);
