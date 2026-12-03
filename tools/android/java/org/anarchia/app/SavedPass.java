package org.anarchia.app;

import android.content.Context;
import android.security.keystore.KeyGenParameterSpec;
import android.security.keystore.KeyProperties;
import java.security.KeyStore;
import javax.crypto.Cipher;
import javax.crypto.KeyGenerator;
import javax.crypto.SecretKey;
import javax.crypto.spec.GCMParameterSpec;

/**
 * "Remember my passphrase on this device": the passphrase is encrypted with a key kept in Android's
 * Keystore (it never leaves it, and is tied to this app on this device). Rust stores only the
 * encrypted bytes, in the app's private folder.
 */
public class SavedPass {
    static final String ALIAS = "anarchia-passphrase";

    static SecretKey key(boolean create) throws Exception {
        KeyStore ks = KeyStore.getInstance("AndroidKeyStore");
        ks.load(null);
        if (!ks.containsAlias(ALIAS)) {
            if (!create) return null;
            KeyGenerator g = KeyGenerator.getInstance(KeyProperties.KEY_ALGORITHM_AES, "AndroidKeyStore");
            g.init(new KeyGenParameterSpec.Builder(ALIAS, KeyProperties.PURPOSE_ENCRYPT | KeyProperties.PURPOSE_DECRYPT)
                    .setBlockModes(KeyProperties.BLOCK_MODE_GCM)
                    .setEncryptionPaddings(KeyProperties.ENCRYPTION_PADDING_NONE)
                    .setKeySize(256)
                    .build());
            return g.generateKey();
        }
        return ((KeyStore.SecretKeyEntry) ks.getEntry(ALIAS, null)).getSecretKey();
    }

    /** Encrypt: [iv length][iv][ciphertext], or null if it didn't work. */
    public static byte[] seal(Context c, byte[] plain) {
        try {
            Cipher ci = Cipher.getInstance("AES/GCM/NoPadding");
            ci.init(Cipher.ENCRYPT_MODE, key(true));
            byte[] iv = ci.getIV();
            byte[] ct = ci.doFinal(plain);
            byte[] out = new byte[1 + iv.length + ct.length];
            out[0] = (byte) iv.length;
            System.arraycopy(iv, 0, out, 1, iv.length);
            System.arraycopy(ct, 0, out, 1 + iv.length, ct.length);
            return out;
        } catch (Exception e) { return null; }
    }

    /** Decrypt what `seal` made, or null (no key any more, or it was changed). */
    public static byte[] open(Context c, byte[] blob) {
        try {
            if (blob == null || blob.length < 2) return null;
            int n = blob[0] & 0xff;
            if (blob.length < 1 + n + 16) return null;
            SecretKey k = key(false);
            if (k == null) return null;
            Cipher ci = Cipher.getInstance("AES/GCM/NoPadding");
            byte[] iv = new byte[n];
            System.arraycopy(blob, 1, iv, 0, n);
            ci.init(Cipher.DECRYPT_MODE, k, new GCMParameterSpec(128, iv));
            return ci.doFinal(blob, 1 + n, blob.length - 1 - n);
        } catch (Exception e) { return null; }
    }

    /** Remove the key (what was encrypted with it can't be opened any more). */
    public static void forget(Context c) {
        try { KeyStore ks = KeyStore.getInstance("AndroidKeyStore"); ks.load(null); ks.deleteEntry(ALIAS); } catch (Exception e) { }
    }
}
