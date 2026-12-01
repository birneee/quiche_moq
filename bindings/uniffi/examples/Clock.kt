// Prints the clock track of the quinn time server, through the UniFFI bindings.
// Arguments: <url> <certificate hash> [objects], built and run by bindings/run-examples.sh

import uniffi.moq.connect

fun main(args: Array<String>) {
    val (url, certificateHash) = args
    val count = args.getOrNull(2)?.toInt()
    val track = connect(url, certificateHash, false).subscribe("clock--second")
    var received = 0
    while (count == null || received < count) {
        val obj = track.nextObject() ?: break
        println(obj.payload.decodeToString())
        received++
    }
}
