package com.shukelabs.leghost.bridge;

import static org.junit.Assert.assertEquals;

import java.util.Arrays;
import org.junit.Test;

public class ProofTest {
    /** The guest has the same vector ({@code src/bridge/loopback.rs}). */
    @Test
    public void aLineProofMatchesTheGuest() {
        byte[] secret = new byte[32];
        Arrays.fill(secret, (byte) 7);
        assertEquals("9294221d4fcdb68097cad35297f3d38d34c4540941a21ce95d5c9791ce9ef846",
                Digests.proof(secret, "guest", 0, "ab".repeat(32), "{\"é\":1}"));
    }

    @Test
    public void aStoredPairingIsReadBack() {
        Pairing pairing = Pairing.random();
        Pairing read = Pairing.parse(pairing.code());
        assertEquals(pairing.code(), read.code());
        assertEquals(pairing.port(), read.port());
    }
}
