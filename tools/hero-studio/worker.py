"""Headless Blender worker for FLIP.

Converts static meshes and retargets Mixamo motion onto a character rig.
Invoked by FLIP as::

    Blender -b --disable-autoexec -P worker.py -- --job job.json

Progress lines keep the original prefixes: ``HERO_START``, ``OK``, ``ERROR``
and ``Skipped:``. Outputs are never overwritten: an existing target is
skipped and a target that appears during the run makes the job fail.
"""
import argparse
import importlib
import math
import json
import os
from pathlib import Path
import sys
import uuid
import traceback

import bpy
from mathutils import Matrix, Vector

RIG = 'Hero T-Pose Rest Rig'
TEST = ['parkour/Running Slide.fbx', 'Pro Rifle Pack/walk forward right.fbx']
FORMATS = {'.blend', '.glb', '.fbx', '.obj'}

parser = argparse.ArgumentParser(description='Static mesh conversion and Mixamo to Hero retargeting at 60 fps')
parser.add_argument('--base', type=Path, help='Character .blend or mesh file')
parser.add_argument('--input', type=Path, default=Path('.'), help='Input folder')
parser.add_argument('--output', type=Path, default=Path(__file__).resolve().parent/'Hero 60fps')
parser.add_argument('--all', action='store_true', help='Process every FBX, including subfolders')
parser.add_argument('--only', nargs='+', help='FBX paths relative to the input folder')
parser.add_argument('--job', type=Path)
args = parser.parse_args(sys.argv[sys.argv.index('--')+1:] if '--' in sys.argv else [])
job = json.loads(args.job.read_text()) if args.job else {}
fps = job.get('fps', 60)
if job:
    if job.get('base'):
        args.base = Path(job['base'])
    args.input = Path(job.get('input', args.input))
    args.output = Path(job.get('output', args.output))
format_override = str(job.get('format') or '').lower().lstrip('.')
if format_override and '.'+format_override not in FORMATS:
    raise ValueError('Unsupported output format: '+format_override)


def select(*objects):
    for obj in bpy.context.view_layer.objects:
        obj.select_set(obj in objects)
    bpy.context.view_layer.objects.active = objects[-1]


def bind(hero, source, first, last):
    addon = next(name for name in bpy.context.preferences.addons.keys() if name.endswith('.retarget'))
    operator = importlib.import_module(addon + '.operators').ConstrainToArmature
    select(hero, source)
    # In background Blender skips invoke(), which normally remembers the starting mode.
    previous = operator.current_m
    operator.current_m = 'OBJECT'
    try:
        bpy.ops.armature.retarget_constrain_to_armature(
            same_bone_names=True, play=False, apply_rotation=False,
            match_object_transform=False, center=False, action_range=False, custom_Frame=first)
    finally:
        operator.current_m = previous
    if not hero.pose.bones['mixamorig:Hips'].constraints:
        raise RuntimeError('Bind failed to constrain the hips')
    select(hero)
    bpy.ops.armature.retarget_bake_constrained_actions(
        do_bake=True, custom_start_end=True, start=first, end=last, step=1, del_col=False)
    if bpy.context.mode != 'OBJECT':
        bpy.ops.object.mode_set(mode='OBJECT')
    return hero.animation_data.action


def import_asset(path, motion=False):
    ext = path.suffix.lower()
    if ext == '.fbx':
        bpy.ops.wm.fbx_import(filepath=str(path), use_anim=True,
                              global_scale=job.get('scale', 1.0) if motion else 1.0,
                              ignore_leaf_bones=job.get('leaf', False))
    elif ext in {'.glb', '.gltf'}:
        bpy.ops.import_scene.gltf(filepath=str(path))
    elif ext == '.obj':
        bpy.ops.wm.obj_import(filepath=str(path))
    else:
        raise ValueError('Unsupported input format')


def load_character():
    if args.base is None:
        raise ValueError('Animated jobs need a base character (.blend or mesh)')
    if args.base.suffix.lower()=='.blend':
        bpy.ops.wm.open_mainfile(filepath=str(args.base.resolve()))
    else:
        bpy.ops.wm.read_homefile(use_empty=True)
        import_asset(args.base)
    scene = bpy.context.scene
    rigs = [o for o in scene.objects if o.type=='ARMATURE' and o.visible_get()
            and any(m.type=='MESH' and m.find_armature()==o for m in scene.objects)]
    hero = next((o for o in rigs if o.name==RIG), None)
    if not hero and len(rigs)!=1:
        raise ValueError('Choose a character with one visible armature and a skinned mesh')
    hero = hero or rigs[0]
    if bpy.context.mode!='OBJECT':
        bpy.ops.object.mode_set(mode='OBJECT')
    scene.use_preview_range=False
    hero.data.pose_position='POSE'
    if hero.animation_data and hero.animation_data.action:
        print('POSE Existing animation detached in the working copy',flush=True)
    hero.animation_data_clear()
    for bone in hero.pose.bones:
        bone.matrix_basis=Matrix.Identity(4)
    bpy.context.view_layer.update()
    return hero


def joints(rig):
    result={}
    for b in rig.pose.bones:
        name=b.name.split(':')[-1].removeprefix('mixamorig')
        if name in result:
            raise ValueError('Ambiguous joint names in '+rig.name)
        result[name]=b
    required={'Hips','Head','Spine'}
    for side in ('Left','Right'):
        required.update(side+part for part in ('Arm','ForeArm','Hand','UpLeg','Leg','Foot'))
    missing=required-result.keys()
    if missing:
        raise ValueError('Mixamo joints missing: '+', '.join(sorted(missing)))
    return result


def rest_points(rig,bones):
    return {key:rig.matrix_world @ b.bone.head_local for key,b in bones.items()}


def basis(points):
    up=(points['Head']-points['Hips']).normalized()
    across=points['LeftArm']-points['RightArm']
    forward=up.cross(across).normalized()
    if forward.length<0.9:
        raise ValueError('Unable to determine rest axes')
    return Matrix((forward.cross(up),forward,up)).transposed()


def classify(points):
    axes=basis(points)
    angles=[]
    for side,sign in [('Left',1),('Right',-1)]:
        arm=points[side+'ForeArm']-points[side+'Arm']
        angles.append(math.degrees(arm.angle(axes.col[0]*sign)))
    if max(angles)<16:
        return 'T'
    if min(angles)>16 and max(angles)<88 and abs(angles[0]-angles[1])<25:
        return 'A'
    return 'Other'


def transfer(hero,source,first,last):
    target=joints(hero)
    driver=joints(source)
    t=rest_points(hero,target)
    s=rest_points(source,driver)
    pose=classify(t)
    source_pose=classify(s)
    mode=job.get('pose','auto')
    print(f'POSE Character {pose} · motion {source_pose} · mode {mode}',flush=True)
    if mode=='auto' and 'Other' in (pose,source_pose):
        raise ValueError('Unclear rest pose. Check the rig before choosing another mode.')
    if mode=='legacy' and (hero.name!=RIG or job.get('sourceExt')!='.fbx' or pose!='T' or source_pose!='T'):
        raise ValueError('Original bind requires Hero T-pose and T-pose FBX. Choose Auto.')
    if mode=='legacy' or (mode=='auto' and pose==source_pose=='T' and hero.name==RIG
                          and not any(b.constraints for b in target.values())
                          and job.get('sourceExt')=='.fbx' and 'mixamorig:Hips' in source.pose.bones):
        return bind(hero,source,first,last)
    # Solve world-space rotations from sampled motion and the actual joint directions.
    # Rest bones and skin weights remain intact. Remove IK only on the working copy.
    for b in hero.pose.bones:
        for constraint in list(b.constraints):
            b.constraints.remove(constraint)
    axes=basis(t) @ basis(s).transposed()
    conversion=axes.to_quaternion()
    inverse=hero.matrix_world.inverted()
    arm_rot=hero.matrix_world.to_quaternion()
    driver_rot=source.matrix_world.to_quaternion()
    ratio=(t['Head']-t['Hips']).length/(s['Head']-s['Hips']).length
    corrections={}
    pairs={'Arm':'ForeArm','ForeArm':'Hand','UpLeg':'Leg','Leg':'Foot','Foot':'ToeBase'}
    for side in ('Left','Right'):
        for part,end in pairs.items():
            name,child=side+part,side+end
            if child in s and child in t:
                corrections[name]=(t[child]-t[name]).rotation_difference(axes @ (s[child]-s[name]))
        for name in target:
            if name.startswith(side+'Hand'):
                corrections[name]=corrections[side+'ForeArm']
    ordered=[]
    for name,b in sorted(target.items(),key=lambda item:len(item[1].parent_recursive)):
        if name not in driver:
            continue
        b.rotation_mode='QUATERNION'
        rest=b.bone.matrix_local.to_quaternion()
        local=b.parent.bone.matrix_local.to_quaternion().inverted() @ rest if b.parent else rest
        corrected=corrections.get(name,Matrix.Identity(3).to_quaternion()) @ arm_rot @ rest
        src_rest=driver_rot @ driver[name].bone.matrix_local.to_quaternion()
        ordered.append((name,b,local,src_rest.inverted() @ conversion.inverted() @ corrected))
    previous={}
    scene=bpy.context.scene
    for frame in range(first,last+1):
        scene.frame_set(frame)
        rotations={}
        for name,b,local,offset in ordered:
            src=source.matrix_world @ driver[name].matrix
            rotation=arm_rot.inverted() @ conversion @ src.to_quaternion() @ offset
            parent=rotations.get(b.parent.name) if b.parent else None
            if b.parent and parent is None:
                parent=b.parent.matrix.to_quaternion()
            q=local.inverted() @ (parent.inverted() @ rotation if parent else rotation)
            if name in previous:
                q.make_compatible(previous[name])
            previous[name]=q
            rotations[b.name]=rotation
            b.rotation_quaternion=q
            b.keyframe_insert('rotation_quaternion',frame=frame,group=b.name)
            if name=='Hips':
                position=t[name]+(axes @ (src.translation-s[name]))*ratio
                b.location=b.bone.matrix_local.inverted() @ (inverse @ position)
                b.keyframe_insert('location',frame=frame,group=b.name)
    return hero.animation_data.action


def meshes(rig):
    return [o for o in bpy.context.scene.objects if o.type=='MESH' and o.find_armature()==rig and o.visible_get()]


def save_asset(target,objects,animated):
    if animated:
        objects_name=objects[-1].name
        first_frame=bpy.context.scene.frame_start
        last_frame=bpy.context.scene.frame_end
    target.parent.mkdir(parents=True,exist_ok=True)
    ext=target.suffix.lower()
    staged=target.with_name(f'.{uuid.uuid4().hex}{ext}')
    try:
        select(*objects)
        if ext=='.blend':
            bpy.ops.wm.save_as_mainfile(filepath=str(staged),relative_remap=True)
            bpy.ops.wm.open_mainfile(filepath=str(staged))
            if animated:
                verify(bpy.context.scene.objects[objects_name],first_frame,last_frame)
        elif ext=='.glb':
            bpy.ops.export_scene.gltf(filepath=str(staged),export_format='GLB',use_selection=True,
                export_animations=animated,export_animation_mode='SCENE',export_frame_range=True,
                export_anim_slide_to_zero=True,export_force_sampling=True)
        elif ext=='.fbx':
            bpy.ops.export_scene.fbx(filepath=str(staged),use_selection=True,add_leaf_bones=False,
                bake_anim=animated,bake_anim_use_all_actions=False,bake_anim_use_nla_strips=False,
                bake_anim_simplify_factor=0,path_mode='COPY',embed_textures=True)
        elif ext=='.obj':
            bpy.ops.wm.obj_export(filepath=str(staged),export_selected_objects=True,export_materials=False)
        else:
            raise ValueError('Unsupported output format')
        if not staged.stat().st_size:
            raise ValueError('Empty output')
        # Hard link: it fails instead of replacing an existing target.
        os.link(staged,target)
    finally:
        staged.unlink(missing_ok=True)


def verify(rig,first,last):
    scene=bpy.context.scene
    mesh=max(meshes(rig),key=lambda obj:len(obj.data.vertices))
    action = rig.animation_data.action
    if scene.render.fps != fps or scene.render.fps_base != 1 or tuple(action.frame_range) != (first,last):
        raise ValueError('Unexpected duration or frame rate')
    if any(b.constraints for b in rig.pose.bones) or mesh.find_armature() != rig:
        raise ValueError('Remaining constraints or invalid armature')
    bag = action.layers[0].strips[0].channelbag(rig.animation_data.action_slot)
    if not bag or not len(bag.fcurves) or any(len(c.keyframe_points)!=last-first+1 for c in bag.fcurves):
        raise ValueError('Incomplete bake')
    poses = []
    for frame in sorted({first, last, *(round(first + (last-first)*i/8) for i in range(1,8))}):
        scene.frame_set(frame)
        obj = mesh.evaluated_get(bpy.context.evaluated_depsgraph_get())
        points = [obj.matrix_world @ obj.data.vertices[i].co for i in range(0,len(obj.data.vertices),17)]
        if not all(math.isfinite(v) for point in points for v in point):
            raise ValueError('Invalid geometry')
        poses.append(points)
    delta = max((x-y).length for pose in poses[1:] for x,y in zip(poses[0],pose))
    if delta < 0.00001:
        raise ValueError('No mesh motion in sampled frames')
    scene.frame_set(first)
    return delta


def convert(path, target):
    if job.get('static'):
        bpy.ops.wm.read_homefile(use_empty=True)
        import_asset(path)
        objects=[o for o in bpy.context.scene.objects if o.type=='MESH']
        if not objects:
            raise ValueError('OBJ contains no mesh')
        save_asset(target,objects,False)
        print('OK',target,flush=True)
        return
    hero=load_character()
    scene=bpy.context.scene
    scene.render.fps=fps
    scene.render.fps_base=1
    original=set(bpy.data.objects)
    import_asset(path,True)
    imported=set(bpy.data.objects)-original
    sources=[o for o in imported if o.type=='ARMATURE' and o.animation_data and o.animation_data.action]
    if len(sources)!=1:
        raise ValueError('Expected one animated Mixamo armature')
    source=sources[0]
    if source.animation_data.nla_tracks:
        source.animation_data.use_nla=False
    job['sourceExt']=path.suffix.lower()
    clip = source.animation_data.action
    start, end = clip.frame_range
    print('SOURCE', path.name, start,end, scene.render.fps,source.name,flush=True)
    factor = fps * scene.render.fps_base / scene.render.fps
    first = job.get("first", 1)
    last = first + round((end-start)*factor)
    bag = clip.layers[0].strips[0].channelbag(source.animation_data.action_slot)
    for curve in bag.fcurves:
        for key in curve.keyframe_points:
            left, center, right = key.handle_left.x, key.co.x, key.handle_right.x
            key.co.x = first + (center-start)*factor
            key.handle_left.x = first + (left-start)*factor
            key.handle_right.x = first + (right-start)*factor
        curve.update()
    scene.render.fps = fps
    scene.render.fps_base = 1
    scene.frame_set(first)
    scene.frame_start, scene.frame_end = first,last
    action = transfer(hero,source,first,last)
    if action == clip:
        raise ValueError('Source Action is still active')
    action.name = target.stem
    for obj in imported:
        bpy.data.objects.remove(obj,do_unlink=True)
    bpy.context.view_layer.update()
    if clip.users == 0:
        bpy.data.actions.remove(clip)
    select(hero)
    delta=verify(hero,first,last)
    save_asset(target,meshes(hero)+[hero],True)
    print(f'OK {target} | {first}–{last} | {(last-first)/fps:.3f}s | motion {delta:.4f} m',flush=True)


def target_for(path):
    if job:
        target = args.output / job['files'][str(path.relative_to(args.input))]
    else:
        target = args.output / path.resolve().relative_to(args.input.resolve()).with_suffix('.blend')
    if format_override:
        target = target.with_suffix('.'+format_override)
    return target


paths = [args.input / item for item in job["files"]] if job else sorted(p for p in args.input.rglob('*') if p.suffix.lower()=='.fbx' and p.is_file()) if args.all else [args.input/p for p in (args.only or TEST)]
if not paths:
    raise RuntimeError('No FBX files found')
errors = 0
for path in paths:
    target = target_for(path)
    if job:
        print('HERO_START', target.name, flush=True)
    if target.exists():
        print('Skipped:',target,flush=True)
        continue
    try:
        convert(path,target)
    except Exception:
        traceback.print_exc()
        print('ERROR', path, str(sys.exc_info()[1]), flush=True)
        errors += 1
if errors:
    raise RuntimeError(f'{errors} files need review')
