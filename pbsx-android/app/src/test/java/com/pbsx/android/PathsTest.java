package com.pbsx.android;

import static org.junit.Assert.*;

import org.junit.Test;

public class PathsTest {
  @Test
  public void deviceNamespacesPreserveValidSplitsAndPunctuation() {
    String prefix = "a".repeat(32);
    for (String tail : new String[] {"", "-", ".Mixed_Case", "-".repeat(32)}) {
      assertEquals("devices/" + prefix + tail, BackupJob.deviceNamespace(prefix + tail));
    }
    assertEquals("devices/" + prefix + "/_abc", BackupJob.deviceNamespace(prefix + "_abc"));
  }

  @Test
  public void acceptsPortableNames() {
    assertEquals(0, Paths.parts(".").length);
    assertArrayEquals(new String[] {"Photos", "猫 photo.jpg"}, Paths.parts("Photos/猫 photo.jpg"));
  }

  @Test
  public void rejectsTraversalAndAmbiguity() {
    for (String path :
        new String[] {"", "/x", "../x", "x/..", "x//y", "x/./y", "x\\y", "x\0y", "x/"}) {
      try {
        Paths.parts(path);
        fail(path);
      } catch (IllegalArgumentException expected) {
      }
    }
  }
}
