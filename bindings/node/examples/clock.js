// Prints the clock track of the quinn time server, through the Node bindings.
// node clock.js <url> <certificate hash> [objects], MOQ_NODE the built addon, see bindings/run-examples.sh

const moq = require(process.env.MOQ_NODE ?? "./moq.node");

async function main() {
  const [url, certificateHash, count] = process.argv.slice(2);
  const session = await moq.connect(url, certificateHash);
  const track = await session.subscribe("clock--second");
  for (let received = 0; count === undefined || received < Number(count); received++) {
    const object = await track.nextObject();
    if (!object) break;
    console.log(object.payload.toString());
  }
}

// the session's tasks keep no Node handles, exit once done
main().then(
  () => process.exit(0),
  (e) => {
    console.error(e);
    process.exit(1);
  },
);
