package com.shukelabs.leghost.bridge;

import static org.junit.Assert.assertEquals;
import static org.junit.Assert.assertThrows;

import java.util.List;
import java.util.Map;
import org.junit.Test;

public class JsonTest {
    /** The vectors of {@code docs/capability-bridge.md} that hold integers only. */
    @Test
    public void theDigestMatchesTheGuest() {
        Map<String, String> vectors = Map.of(
                "{\"sort\":\"duration_desc\",\"filter\":{\"media_type\":\"video\"},\"limit\":20}",
                "a9a83ee45388e790690d5f5683782ecf738d5f703189c18b139a01f29c8bce4a",
                "{\"destination\":\"guest_workspace\"}",
                "8045fd38b79820c6825bd8096a324dea1431cfe9e3e17870b1592de88295a750",
                "{\"\\uE000\":\"bmp\",\"\\uD834\\uDD1E\":\"supp\"}",
                "73e96d65d5acff2a00259e91342ce76055ab13ce7809e00e9920246333341f59");
        vectors.forEach((text, digest) ->
                assertEquals(digest, Digests.sha256(Json.write(Json.parse(text)))));
    }

    @Test
    public void theCanonicalFormSpellsAValueOneWay() {
        assertEquals("{\"a\":[1,0,-5,true,null,{}],\"b\":\"\\u0001\\n\\\"/é\"}", Json.write(Json.parse(
                " { \"b\" : \"\\u0001\\n\\\"\\/\\u00e9\", \"a\":[1.0,-0,-5e0,true,null,{}]} ")));
    }

    @Test
    public void aNumberTheHostDoesNotTakeHasNoCanonicalForm() {
        for (String text : List.of("1.5", "1e-6", "1e21", "9007199254740993")) {
            Object value = Json.parse(text);
            assertThrows(text, IllegalArgumentException.class, () -> Json.write(value));
        }
    }

    @Test
    public void anythingElseThanStrictJsonIsRefused() {
        for (String text : List.of("", "{", "{\"a\":1,}", "{\"a\":1,\"\\u0061\":2}", "[1 2]", "01", "1.",
                "+1", "1e400", "1e-400", "NaN", "'a'", "\"\\x\"", "\"\\uD800\"", "\"a\nb\"", "\"\\u00g0\"",
                "nul", "{} {}", "[".repeat(65) + "]".repeat(65))) {
            assertThrows(text, IllegalArgumentException.class, () -> Json.parse(text));
        }
        Json.parse("[".repeat(64) + "]".repeat(64));
    }
}
